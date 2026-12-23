//! Tauri shell: exposes the Halcyon core to the web UI.
//!
//! Commands are thin wrappers around `halcyon-core`. Queries share one
//! database connection; a sync opens its own, which SQLite's WAL mode lets
//! run alongside the UI's reads.
//!
//! Tauri runs commands without `async` on the main thread, where they hold
//! up the window while they wait for the database lock or read many rows.
//! Queries that can take a moment (lists, search, cases, invoices) are
//! therefore `async`; quick single-row writes stay plain.

mod attach;
mod clipboard;
mod drafts;
mod logfile;
mod network;
mod outbox;
mod safety;
mod watch;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use halcyon_core::assignments::{Assignment, AssignmentPreview, Placement, Target};
use halcyon_core::autoconfig::{self, Candidate};
use halcyon_core::brand::{self, BrandLogo};
use halcyon_core::bundles::{Bundle, BundlePatch, Presentation};
use halcyon_core::cases::{CaseStatus, CaseView};
use halcyon_core::content::{self, Attachment, Rendered};
use halcyon_core::imap::{self, Credentials};
use halcyon_core::invoices::{self, AccountKindInfo, InvoiceExportReport, InvoiceRecord};
use halcyon_core::linker;
use halcyon_core::model::{
    Account, AccountKind, AuthMethod, FolderRole, MessageSummary, ServerConfig,
};
use halcyon_core::oauth;
use halcyon_core::reply::ReplyKind;
use halcyon_core::secrets::{self, SecretKind};
use halcyon_core::store::{CachedLogo, Store};
use halcyon_core::sync::{self, SyncEvent};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

const LIST_LIMIT: usize = 500;

struct AppState {
    db_path: PathBuf,
    store: Mutex<Store>,
    syncing: AtomicBool,
    /// A background run sending queued local changes is active …
    flushing: AtomicBool,
    /// … and more changes arrived while it ran.
    flush_again: AtomicBool,
    watchers: watch::Watchers,
    outbox: outbox::Outbox,
    drafts: drafts::DraftSync,
    dropped: attach::Dropped,
    closing: safety::Closing,
    logo_semaphore: tokio::sync::Semaphore,
    /// The case linker is running …
    linking: AtomicBool,
    /// … and new mail arrived meanwhile.
    link_again: AtomicBool,
    /// Servers a freshly typed password may go to, per lower-cased address.
    ///
    /// The account dialog asks for the password only after the server check
    /// passed; this list makes the backend enforce the same order, so no
    /// front end can send a password to an unchecked host. IMAP entries got
    /// here by a successful connection (TLS certificate valid for the host);
    /// SMTP entries only if the provider published them, as there is no
    /// SMTP check yet.
    verified_servers: Mutex<HashMap<String, Vec<ServerConfig>>>,
}

/// Errors cross the IPC boundary as plain strings.
type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Serialize)]
struct FolderInfo {
    id: i64,
    path: String,
    name: String,
    depth: usize,
    role: Option<FolderRole>,
    selectable: bool,
    unread: i64,
    total: i64,
}

#[derive(Serialize)]
struct AccountInfo {
    id: i64,
    email: String,
    display_name: Option<String>,
    unread_inbox: i64,
    folders: Vec<FolderInfo>,
}

#[derive(Serialize)]
struct Overview {
    accounts: Vec<AccountInfo>,
    unread_inbox: i64,
}

fn folder_display_and_depth(
    path: &str,
    delimiter: Option<&str>,
    role: Option<FolderRole>,
) -> (String, usize) {
    let decoded = halcyon_core::utf7::decode(path);
    if role == Some(FolderRole::Inbox) && path.eq_ignore_ascii_case("INBOX") {
        return ("Posteingang".to_string(), 0);
    }
    let depth = delimiter
        .filter(|d| !d.is_empty())
        .map(|d| decoded.split(d).count().saturating_sub(1))
        .unwrap_or(0);
    // Known folders get one German name, whatever the server calls them
    // ("Sent Items", "Gesendete Objekte", …).
    let german = match role {
        Some(FolderRole::Sent) => Some("Gesendet"),
        Some(FolderRole::Drafts) => Some("Entwürfe"),
        Some(FolderRole::Archive) => Some("Archiv"),
        Some(FolderRole::Junk) => Some("Spam"),
        Some(FolderRole::Trash) => Some("Papierkorb"),
        Some(FolderRole::All) => Some("Alle Nachrichten"),
        Some(FolderRole::Flagged) => Some("Markiert"),
        _ => None,
    };
    if let Some(name) = german {
        return (name.to_string(), depth);
    }
    if let Some(delim) = delimiter.filter(|d| !d.is_empty()) {
        let parts: Vec<&str> = decoded.split(delim).collect();
        if parts.len() > 1 {
            let depth = parts.len() - 1;
            let name = parts
                .last()
                .copied()
                .filter(|s| !s.is_empty())
                .unwrap_or(&decoded);
            return (name.to_string(), depth);
        }
    }
    (decoded, 0)
}

/// Two folders with the same German name (a server keeping "Sent" and
/// "Sent Items") show the server's name too, so the user can tell them apart.
fn disambiguate(folders: &mut [FolderInfo]) {
    let names: Vec<String> = folders.iter().map(|f| f.name.clone()).collect();
    for f in folders.iter_mut() {
        if names.iter().filter(|n| **n == f.name).count() > 1 {
            let leaf = halcyon_core::utf7::decode(&f.path);
            let leaf = leaf.rsplit(['/', '.']).next().unwrap_or(&leaf).to_string();
            if leaf != f.name {
                f.name = format!("{} ({leaf})", f.name);
            }
        }
    }
}

fn folder_sort_key(folder: &FolderInfo) -> (u8, String) {
    let rank = match folder.role {
        Some(FolderRole::Inbox) => 0,
        Some(FolderRole::Sent) => 1,
        Some(FolderRole::Drafts) => 2,
        Some(FolderRole::Archive) => 3,
        Some(FolderRole::Junk) => 4,
        Some(FolderRole::Trash) => 5,
        Some(FolderRole::All) => 6,
        Some(FolderRole::Flagged) => 7,
        None => 8,
    };
    (rank, folder.path.to_lowercase())
}

#[tauri::command]
async fn overview(state: State<'_, AppState>) -> CmdResult<Overview> {
    let store = state.store.lock().map_err(err)?;
    let unread_by_folder = store.unread_counts_by_folder().map_err(err)?;
    let accounts = store
        .accounts()
        .map_err(err)?
        .into_iter()
        .map(|a| {
            let mut folders: Vec<FolderInfo> = store
                .folders(a.id)?
                .into_iter()
                .map(|f| {
                    let (name, depth) =
                        folder_display_and_depth(&f.path, f.delimiter.as_deref(), f.role);
                    let unread = unread_by_folder.get(&f.id).copied().unwrap_or(0);
                    let total = store.message_count(f.id).unwrap_or(0);
                    FolderInfo {
                        id: f.id,
                        path: f.path,
                        name,
                        depth,
                        role: f.role,
                        selectable: f.selectable,
                        unread,
                        total,
                    }
                })
                .collect();
            folders.sort_by_key(folder_sort_key);
            disambiguate(&mut folders);
            Ok(AccountInfo {
                unread_inbox: store.unread_count(Some(a.id), Some(FolderRole::Inbox))?,
                id: a.id,
                email: a.email,
                display_name: a.display_name,
                folders,
            })
        })
        .collect::<halcyon_core::Result<_>>()
        .map_err(err)?;
    Ok(Overview {
        accounts,
        unread_inbox: store
            .unread_count(None, Some(FolderRole::Inbox))
            .map_err(err)?,
    })
}

#[tauri::command]
async fn messages(
    state: State<'_, AppState>,
    account_id: Option<i64>,
    role: Option<String>,
    folder_id: Option<i64>,
) -> CmdResult<Vec<MessageSummary>> {
    let store = state.store.lock().map_err(err)?;
    if let Some(fid) = folder_id {
        return store.folder_messages(fid, LIST_LIMIT).map_err(err);
    }
    let role = role.as_deref().and_then(FolderRole::parse);
    store.messages(account_id, role, LIST_LIMIT).map_err(err)
}

/// Inbox mail since a time, for the window "Heute" shows (see `Store::inbox_since`).
#[tauri::command]
async fn inbox_since(state: State<'_, AppState>, since: i64) -> CmdResult<Vec<MessageSummary>> {
    state
        .store
        .lock()
        .map_err(err)?
        .inbox_since(since, 3_000)
        .map_err(err)
}

#[tauri::command]
async fn search(state: State<'_, AppState>, query: String) -> CmdResult<Vec<MessageSummary>> {
    state
        .store
        .lock()
        .map_err(err)?
        .search(&query, LIST_LIMIT)
        .map_err(err)
}

#[derive(Serialize)]
struct DiscoverResult {
    candidates: Vec<Candidate>,
    reachable_index: Option<usize>,
    probe_error: Option<String>,
}

#[tauri::command]
fn list_accounts(state: State<'_, AppState>) -> CmdResult<Vec<Account>> {
    state.store.lock().map_err(err)?.accounts().map_err(err)
}

#[tauri::command]
async fn discover_account(state: State<'_, AppState>, email: String) -> CmdResult<DiscoverResult> {
    let candidates = autoconfig::discover(&email).await.map_err(err)?;
    let key = email.trim().to_lowercase();
    let published_smtp: Vec<ServerConfig> = candidates
        .iter()
        .filter(|c| c.source.is_authoritative())
        .filter_map(|c| c.smtp.clone())
        .collect();
    state
        .verified_servers
        .lock()
        .map_err(err)?
        .insert(key.clone(), published_smtp);
    let mut reachable_index = None;
    let mut first_error = None;

    for (idx, candidate) in candidates.iter().take(5).enumerate() {
        match imap::connect(&candidate.imap).await {
            Ok(mut client) => {
                let _ = client.run_command_and_check_ok("LOGOUT", None).await;
                reachable_index = Some(idx);
                mark_verified(&state, &key, &candidate.imap)?;
                break;
            }
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e.to_string());
                }
            }
        }
    }

    Ok(DiscoverResult {
        candidates,
        reachable_index,
        probe_error: if reachable_index.is_some() {
            None
        } else {
            first_error
        },
    })
}

fn mark_verified(state: &State<'_, AppState>, email: &str, server: &ServerConfig) -> CmdResult<()> {
    let mut verified = state.verified_servers.lock().map_err(err)?;
    let list = verified.entry(email.trim().to_lowercase()).or_default();
    if !list.iter().any(|s| s.same_endpoint(server)) {
        list.push(server.clone());
    }
    Ok(())
}

/// Whether a freshly typed password may be sent to (or stored for) `server`:
/// it passed the check in this session, or the account already uses it.
fn may_receive_password(
    state: &State<'_, AppState>,
    email: &str,
    server: &ServerConfig,
) -> CmdResult<bool> {
    let key = email.trim().to_lowercase();
    if state
        .verified_servers
        .lock()
        .map_err(err)?
        .get(&key)
        .is_some_and(|list| list.iter().any(|s| s.same_endpoint(server)))
    {
        return Ok(true);
    }
    let existing = state
        .store
        .lock()
        .map_err(err)?
        .account_by_email(&key)
        .map_err(err)?;
    Ok(existing.is_some_and(|a| {
        a.imap.same_endpoint(server) || a.smtp.as_ref().is_some_and(|m| m.same_endpoint(server))
    }))
}

/// Whether the account's server signs in with OAuth, and whether this build
/// can (has a client ID for the provider).
#[tauri::command]
fn oauth_provider(server: ServerConfig) -> Option<oauth::ProviderInfo> {
    oauth::provider_info(&server)
}

/// Signs in at the provider in the system browser and keeps the refresh
/// token. The account itself is saved afterwards with `save_account`.
#[tauri::command]
async fn oauth_sign_in(email: String, server: ServerConfig) -> CmdResult<()> {
    let email = email.trim().to_string();
    let provider = oauth::provider_for(&server.host)
        .ok_or("Für diesen Server gibt es keine Anmeldung über den Anbieter.")?;
    let tokens = oauth::sign_in(provider, &email, |url| {
        tauri_plugin_opener::open_url(url, None::<&str>)
            .map_err(|e| halcyon_core::Error::Other(e.to_string()))
    })
    .await
    .map_err(err)?;
    oauth::complete_sign_in(&email, &tokens).await.map_err(err)
}

/// Checks that the server is reachable, speaks IMAP and presents a valid TLS
/// certificate for its name – without sending any credentials. Only servers
/// that pass may receive the password afterwards.
#[tauri::command]
async fn check_server(
    state: State<'_, AppState>,
    email: String,
    server: ServerConfig,
) -> CmdResult<String> {
    server.validate().map_err(err)?;
    let mut client = imap::connect(&server).await.map_err(err)?;
    let _ = client.run_command_and_check_ok("LOGOUT", None).await;
    mark_verified(&state, &email, &server)?;
    Ok(format!(
        "{} ist erreichbar und sicher verbunden.",
        server.host
    ))
}

/// With a provider sign-in (OAuth) for incoming mail there is no password
/// to give to a new outgoing server, so that one has to belong to the same
/// provider.
fn check_oauth_smtp(account: &Account, has_password: bool) -> CmdResult<()> {
    let Some(smtp) = &account.smtp else {
        return Ok(());
    };
    if account.imap.auth != AuthMethod::OAuth2 || has_password {
        return Ok(());
    }
    let provider = |s: &ServerConfig| oauth::provider_for(&s.host).map(|p| p.id);
    if smtp.auth == AuthMethod::OAuth2 && provider(smtp) == provider(&account.imap) {
        return Ok(());
    }
    Err(
        "Bei der Anmeldung über den Anbieter muss auch der Postausgangsserver zu diesem Anbieter \
         gehören. Für einen anderen Server bitte ein App-Passwort verwenden."
            .into(),
    )
}

#[tauri::command]
async fn save_account(
    app: AppHandle,
    state: State<'_, AppState>,
    mut account: Account,
    password: Option<String>,
) -> CmdResult<Account> {
    account.email = account.email.trim().to_string();
    account.display_name = account
        .display_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let pw = password.filter(|s| !s.is_empty());

    account.imap.validate().map_err(err)?;
    if let Some(smtp) = &account.smtp {
        smtp.validate().map_err(err)?;
    }

    // Editing an account must not silently send the stored password to a
    // different server: changed connection settings require the password
    // again. The address is the keychain key and cannot change.
    if account.id != 0 {
        let existing = state
            .store
            .lock()
            .map_err(err)?
            .accounts()
            .map_err(err)?
            .into_iter()
            .find(|a| a.id == account.id)
            .ok_or_else(|| "Konto nicht gefunden.".to_string())?;
        account.email = existing.email.clone();
        let imap_changed = !existing.imap.same_endpoint(&account.imap);
        let smtp_changed = match (&existing.smtp, &account.smtp) {
            (Some(a), Some(b)) => !a.same_endpoint(b),
            (None, Some(_)) => true,
            _ => false,
        };
        if (imap_changed || smtp_changed)
            && pw.is_none()
            && account.imap.auth == AuthMethod::Password
        {
            return Err(
                "Die Servereinstellungen wurden geändert. Bitte gib das Passwort erneut ein, \
                 damit es nicht ungeprüft an einen anderen Server geht."
                    .into(),
            );
        }
        // The provider sign-in covers only the provider's servers. A stored
        // password must not follow to a new outgoing server unasked.
        if smtp_changed {
            check_oauth_smtp(&account, pw.is_some())?;
        }
    } else {
        check_oauth_smtp(&account, pw.is_some())?;
    }

    if pw.is_some() && !may_receive_password(&state, &account.email, &account.imap)? {
        return Err(
            "Bitte zuerst den Server prüfen – erst danach wird das Passwort gesendet.".into(),
        );
    }
    // The SMTP password is only stored now and sent later; keep it only for
    // a server we have reason to trust: the IMAP host itself, a server the
    // provider published, or the one the account already uses.
    let smtp_trusted = match &account.smtp {
        Some(smtp) => {
            let known = smtp.host.eq_ignore_ascii_case(&account.imap.host)
                || may_receive_password(&state, &account.email, smtp)?;
            // Like the IMAP check: reachable with a valid certificate, no
            // password sent. Only then the password is kept for it.
            known
                || (pw.is_some()
                    && halcyon_core::send::check_smtp(smtp)
                        .await
                        .map_err(|e| format!("Postausgangsserver: {e}"))
                        .is_ok())
        }
        None => false,
    };

    if let Some(ref pw) = pw
        && account.imap.auth == AuthMethod::Password
    {
        imap::probe(&account.imap, &Credentials::Password(pw.clone()))
            .await
            .map_err(err)?;
    } else if account.imap.auth == AuthMethod::OAuth2 {
        // Signed in just before (`oauth_sign_in`); the token must work here.
        let token = oauth::access_token(&account).await.map_err(err)?;
        imap::probe(&account.imap, &Credentials::OAuth2(token))
            .await
            .map_err(err)?;
    } else if account.id == 0 {
        let mut client = imap::connect(&account.imap).await.map_err(err)?;
        let _ = client.run_command_and_check_ok("LOGOUT", None).await;
    }

    let saved = {
        let store = state.store.lock().map_err(err)?;
        if account.id == 0 {
            if store
                .account_by_email(&account.email)
                .map_err(err)?
                .is_some()
            {
                return Err(format!("Konto {} ist bereits eingerichtet.", account.email));
            }
            store.add_account(&account).map_err(err)?
        } else {
            store.update_account(&account).map_err(err)?;
            account
        }
    };

    if let Some(pw) = pw {
        let email = saved.email.clone();
        let has_smtp = smtp_trusted;
        tauri::async_runtime::spawn_blocking(move || -> halcyon_core::Result<()> {
            secrets::store(&email, SecretKind::ImapPassword, &pw)?;
            if has_smtp {
                secrets::store(&email, SecretKind::SmtpPassword, &pw)?;
            }
            Ok(())
        })
        .await
        .map_err(err)?
        .map_err(err)?;
    }

    // The new or changed account gets a live watcher, and a first sync
    // creates its folders.
    state.watchers.forgive(saved.id);
    watch::restart(&app);
    begin_sync(&app);
    Ok(saved)
}

#[tauri::command]
async fn delete_account(app: AppHandle, state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    let email = {
        let store = state.store.lock().map_err(err)?;
        let accounts = store.accounts().map_err(err)?;
        let acc = accounts
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(|| "Konto nicht gefunden.".to_string())?;
        store.remove_account(id).map_err(err)?;
        acc.email
    };

    oauth::forget(&email);
    tauri::async_runtime::spawn_blocking(move || -> halcyon_core::Result<()> {
        secrets::delete(&email, SecretKind::ImapPassword)?;
        secrets::delete(&email, SecretKind::SmtpPassword)?;
        secrets::delete(&email, SecretKind::OAuthRefreshToken)?;
        Ok(())
    })
    .await
    .map_err(err)?
    .map_err(err)?;

    watch::restart(&app);
    Ok(())
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SyncUpdate {
    Started,
    Account {
        email: String,
    },
    Folder {
        email: String,
        path: String,
        done: usize,
        total: usize,
    },
    Failed {
        email: String,
        error: String,
    },
    Bodies {
        email: String,
        path: String,
        done: usize,
        total: usize,
    },
    Finished {
        new_messages: usize,
    },
}

/// Starts syncing all accounts in the background. Progress arrives as
/// `sync` events; a second call while a sync runs is ignored.
#[tauri::command]
fn start_sync(app: AppHandle) -> CmdResult<bool> {
    Ok(begin_sync(&app))
}

/// Starts a full sync of all accounts unless one is running.
fn begin_sync(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    if state.syncing.swap(true, Ordering::SeqCst) {
        return false;
    }
    let app = app.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn(async move {
        let new_messages = run_sync(&app, &db_path).await;
        let _ = app.emit("sync", SyncUpdate::Finished { new_messages });
        schedule_link(&app);
        let state = app.state::<AppState>();
        state.syncing.store(false, Ordering::SeqCst);
        // Changes made while the sync ran were not part of its first step.
        let pending = state
            .store
            .lock()
            .map(|s| s.has_pending_ops().unwrap_or(false))
            .unwrap_or(false);
        if pending {
            schedule_flush(&app);
        }
    });
    true
}

async fn run_sync(app: &AppHandle, db_path: &std::path::Path) -> usize {
    let emit = |u: SyncUpdate| {
        let _ = app.emit("sync", u);
    };
    emit(SyncUpdate::Started);
    let mut store = match Store::open(db_path) {
        Ok(s) => s,
        Err(e) => {
            emit(SyncUpdate::Failed {
                email: String::new(),
                error: e.to_string(),
            });
            return 0;
        }
    };
    let accounts = store.accounts().unwrap_or_default();
    let mut total_new = 0;
    for account in accounts {
        let email = account.email.clone();
        emit(SyncUpdate::Account {
            email: email.clone(),
        });
        let credentials = match oauth::imap_credentials(&account).await {
            Ok(c) => c,
            Err(e) => {
                emit(SyncUpdate::Failed {
                    email,
                    error: e.to_string(),
                });
                continue;
            }
        };
        let result = sync::sync_account(&mut store, &account, &credentials, |event| match event {
            SyncEvent::FolderStarted { path, new_messages } if new_messages > 0 => {
                emit(SyncUpdate::Folder {
                    email: email.clone(),
                    path: path.to_string(),
                    done: 0,
                    total: new_messages,
                })
            }
            SyncEvent::Progress { path, done, total } => emit(SyncUpdate::Folder {
                email: email.clone(),
                path: path.to_string(),
                done,
                total,
            }),
            SyncEvent::Bodies { path, done, total } => emit(SyncUpdate::Bodies {
                email: email.clone(),
                path: path.to_string(),
                done,
                total,
            }),
            SyncEvent::FolderFailed { path, error } => emit(SyncUpdate::Failed {
                email: email.clone(),
                error: format!("{path}: {error}"),
            }),
            _ => {}
        })
        .await;
        // Asked for by the user, so it runs with a refused password too. If
        // the server takes it again, live mail comes back as well.
        let watchers = &app.state::<AppState>().watchers;
        let was_locked_out = watchers.locked_out(account.id).is_some();
        watchers.login_result(account.id, &result);
        if was_locked_out && result.is_ok() {
            watch::restart(app);
        }
        match result {
            Ok(report) => {
                total_new += report.new_messages;
                report_refused(app, &account.email, report.changes_refused);
            }
            Err(e) => emit(SyncUpdate::Failed {
                email: email.clone(),
                error: e.to_string(),
            }),
        }
    }
    total_new
}

#[derive(Serialize)]
struct MessageView {
    rendered: Rendered,
    attachments: Vec<Attachment>,
    otp_code: Option<String>,
}

/// The raw message from the store, or downloaded now if it is not there yet.
async fn raw_message(state: &State<'_, AppState>, message_id: i64) -> CmdResult<Vec<u8>> {
    let (stored, message, account) = {
        let store = state.store.lock().map_err(err)?;
        let stored = store.body(message_id).map_err(err)?;
        let message = store.message(message_id).map_err(err)?;
        let account = match &message {
            Some(m) => store
                .accounts()
                .map_err(err)?
                .into_iter()
                .find(|a| a.id == m.account_id),
            None => None,
        };
        (stored, message, account)
    };
    if let Some(raw) = stored {
        return Ok(raw);
    }
    let message = message.ok_or("Nachricht nicht gefunden.")?;
    let account = account.ok_or("Konto nicht gefunden.")?;
    let credentials = oauth::imap_credentials(&account).await.map_err(err)?;
    let raw = sync::download_message(
        &account,
        &credentials,
        &message.folder_path,
        message.header.uid,
    )
    .await
    .map_err(err)?;
    state
        .store
        .lock()
        .map_err(err)?
        .store_body(message_id, &raw)
        .map_err(err)?;
    Ok(raw)
}

/// Content of a message as a sandbox-ready document. Remote images load when
/// `allow_remote` is set or the sender was previously trusted by the user.
#[tauri::command]
async fn message_content(
    state: State<'_, AppState>,
    id: i64,
    allow_remote: bool,
    dark: bool,
) -> CmdResult<MessageView> {
    let (trusted, subject) = {
        let store = state.store.lock().map_err(err)?;
        match store.message(id).map_err(err)? {
            Some(msg) => {
                let t = if allow_remote {
                    true
                } else {
                    match msg.header.from_addr.as_deref() {
                        Some(addr) => store.is_remote_sender_trusted(addr).map_err(err)?,
                        None => false,
                    }
                };
                (t, msg.header.subject)
            }
            None => (allow_remote, None),
        }
    };
    let raw = raw_message(&state, id).await?;
    let parsed = content::parse(&raw);
    let otp_code = halcyon_core::extract::otp::find_codes(
        subject.as_deref().unwrap_or(""),
        parsed.text.as_deref().unwrap_or(""),
    )
    .into_iter()
    .find(|c| c.confidence >= 0.7)
    .map(|c| c.code);
    Ok(MessageView {
        rendered: content::render(&parsed, allow_remote || trusted, dark),
        attachments: parsed.attachments.clone(),
        otp_code,
    })
}

#[derive(Serialize)]
struct MaskedPreview {
    allowed: bool,
    confidential_reason: Option<String>,
    masked_subject: String,
    masked_body: String,
    replacements: usize,
}

/// Checks whether a message may leave the device for external analysis and
/// returns its locally PII-masked subject and body.
#[tauri::command]
async fn mask_message_preview(state: State<'_, AppState>, id: i64) -> CmdResult<MaskedPreview> {
    let msg = {
        let store = state.store.lock().map_err(err)?;
        store
            .message(id)
            .map_err(err)?
            .ok_or("Nachricht nicht gefunden.")?
    };
    let raw = raw_message(&state, id).await?;
    let parsed = content::parse(&raw);
    let subject = msg.header.subject.as_deref().unwrap_or("");
    let body_text = parsed
        .text
        .as_deref()
        .or(msg.preview.as_deref())
        .unwrap_or("");
    let reason = halcyon_core::mask::check_confidential(subject, body_text, false);
    let confidential_reason = reason.map(|r| match r {
        halcyon_core::mask::ConfidentialityReason::OneTimeCode => {
            "Enthält einen Einmalcode (2FA/TAN)".to_string()
        }
        halcyon_core::mask::ConfidentialityReason::PasswordOrSecret => {
            "Enthält Zugangsdaten oder einen Passwort-Link".to_string()
        }
        halcyon_core::mask::ConfidentialityReason::ConfidentialCategory => {
            "Vertrauliche Kategorie".to_string()
        }
    });
    let mut known_names = Vec::new();
    if let Some(name) = msg.header.from_name.as_deref()
        && !name.trim().is_empty()
    {
        known_names.push(name.trim().to_string());
    }
    let masked = halcyon_core::mask::mask_message(subject, body_text, &known_names);
    Ok(MaskedPreview {
        allowed: confidential_reason.is_none(),
        confidential_reason,
        masked_subject: masked.subject,
        masked_body: masked.body,
        replacements: masked.redactions,
    })
}

/// Remembers a sender so remote images in future messages load automatically.
#[tauri::command]
async fn trust_remote_sender(state: State<'_, AppState>, sender: String) -> CmdResult<()> {
    let store = state.store.lock().map_err(err)?;
    store.trust_remote_sender(&sender).map_err(err)
}

#[derive(Serialize)]
struct ComposeSeed {
    account_id: i64,
    draft: halcyon_core::reply::DraftSeed,
    /// The original's files, when forwarding.
    attachments: Vec<halcyon_core::draft_files::DraftFile>,
}

/// Pre-fills a reply, reply-all or forward for a message.
#[tauri::command]
async fn compose_reply(
    state: State<'_, AppState>,
    id: i64,
    kind: ReplyKind,
    utc_offset_minutes: i32,
) -> CmdResult<ComposeSeed> {
    let raw = raw_message(&state, id).await?;
    let text = content::parse(&raw).text.unwrap_or_default();
    let (message, own, attachments) = {
        let store = state.store.lock().map_err(err)?;
        let attachments = match kind {
            ReplyKind::Forward => store.files_to_forward(&raw, outbox::now()).map_err(err)?,
            _ => Vec::new(),
        };
        let message = store
            .message(id)
            .map_err(err)?
            .ok_or("Nachricht nicht gefunden.")?;
        let own: Vec<String> = store
            .accounts()
            .map_err(err)?
            .into_iter()
            .map(|a| a.email.to_lowercase())
            .collect();
        (message, own, attachments)
    };
    Ok(ComposeSeed {
        account_id: message.account_id,
        draft: halcyon_core::reply::prepare(kind, &message.header, &text, &own, utc_offset_minutes),
        attachments,
    })
}

#[derive(Serialize)]
struct SendTicket {
    id: i64,
    send_after: i64,
}

/// Builds the message and puts it into the outbox. It leaves after the undo
/// window unless [`cancel_send`] takes it back.
#[tauri::command]
async fn send_message(
    app: AppHandle,
    state: State<'_, AppState>,
    draft: halcyon_core::send::Draft,
    draft_id: Option<i64>,
) -> CmdResult<SendTicket> {
    let store = state.store.lock().map_err(err)?;
    let account = store
        .accounts()
        .map_err(err)?
        .into_iter()
        .find(|a| a.id == draft.account_id)
        .ok_or("Konto nicht gefunden.")?;
    if account.smtp.is_none() {
        return Err("Für dieses Konto ist kein Postausgangsserver eingerichtet.".into());
    }
    let files = store.outgoing_files(&draft.attachments).map_err(err)?;
    let built = halcyon_core::send::build(&draft, &files, &account, std::time::SystemTime::now())
        .map_err(|e| match e {
        halcyon_core::Error::InvalidAddress(a) => format!("Ungültige Adresse: {a}"),
        halcyon_core::Error::Other(m) if m == "no recipients" => {
            "Bitte mindestens einen Empfänger angeben.".into()
        }
        e => e.to_string(),
    })?;
    let send_after = outbox::now() + outbox::UNDO_SECONDS;
    let id = store
        .queue_outgoing(&draft, &built, send_after)
        .map_err(err)?;
    // The draft has done its job; "Rückgängig" brings the text back as a
    // new one.
    if let Some(draft_id) = draft_id {
        store.discard_draft(draft_id).map_err(err)?;
    }
    drop(store);
    if draft_id.is_some() {
        drafts::schedule(&app);
    }
    state.outbox.wake.notify_one();
    Ok(SendTicket { id, send_after })
}

/// "Rückgängig" or "Bearbeiten": a message that has not left goes back to the
/// editor, saved as a draft. `None` if it is already on its way.
#[tauri::command]
fn take_back(
    state: State<'_, AppState>,
    id: i64,
) -> CmdResult<Option<halcyon_core::drafts::StoredDraft>> {
    state
        .store
        .lock()
        .map_err(err)?
        .outgoing_to_draft(id, outbox::now())
        .map_err(err)
}

/// "Jetzt versuchen" in the outbox.
#[tauri::command]
fn retry_outgoing(state: State<'_, AppState>, id: i64) -> CmdResult<bool> {
    let due = state
        .store
        .lock()
        .map_err(err)?
        .retry_outgoing(id, outbox::now())
        .map_err(err)?;
    state.outbox.wake.notify_one();
    Ok(due)
}

#[tauri::command]
fn discard_outgoing(state: State<'_, AppState>, id: i64) -> CmdResult<bool> {
    state
        .store
        .lock()
        .map_err(err)?
        .discard_outgoing(id)
        .map_err(err)
}

#[tauri::command]
fn outbox_list(state: State<'_, AppState>) -> CmdResult<Vec<halcyon_core::store::OutboxEntry>> {
    state.store.lock().map_err(err)?.outbox().map_err(err)
}

/// Opens a link from a message in the system browser or mail handler.
/// Only web and mail links: anything else (file:, custom app schemes) could
/// start programs.
#[tauri::command]
fn open_link(url: String) -> CmdResult<()> {
    let lower = url.trim().to_ascii_lowercase();
    if !(lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:"))
    {
        return Err("Dieser Link-Typ wird nicht geöffnet.".into());
    }
    tauri_plugin_opener::open_url(url.trim(), None::<&str>).map_err(err)
}

/// Saves an attachment to the downloads folder (never overwriting) and shows
/// it in the file manager. Attachments are not opened directly, so a
/// disguised program cannot start with one click.
#[tauri::command]
async fn save_attachment(state: State<'_, AppState>, id: i64, part: u32) -> CmdResult<String> {
    let raw = raw_message(&state, id).await?;
    let parsed = content::parse(&raw);
    let info = parsed
        .attachments
        .iter()
        .find(|a| a.part == part)
        .ok_or("Anhang nicht gefunden.")?;
    let data = content::attachment_data(&raw, part).ok_or("Anhang nicht lesbar.")?;
    let dir = directories::UserDirs::new()
        .and_then(|d| d.download_dir().map(|p| p.to_path_buf()))
        .ok_or("Kein Download-Ordner gefunden.")?;
    let path = unique_path(&dir, &content::safe_file_name(&info.name));
    std::fs::write(&path, data).map_err(err)?;
    let _ = tauri_plugin_opener::reveal_item_in_dir(&path);
    Ok(path.display().to_string())
}

/// Returns a `data:` URL for a safe raster image attachment so it can be
/// previewed directly inside Halcyon without saving to disk first.
#[tauri::command]
async fn preview_image_attachment(
    state: State<'_, AppState>,
    id: i64,
    part: u32,
) -> CmdResult<String> {
    let raw = raw_message(&state, id).await?;
    content::image_attachment_data_url(&raw, part)
        .ok_or_else(|| "Bildanhang konnte nicht geladen werden.".to_string())
}

/// `name.pdf`, else `name (2).pdf`, `name (3).pdf`, …
fn unique_path(dir: &std::path::Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("an unused name exists")
}

/// Maps the UI's flag names to IMAP system flags. Only these two can be set
/// from the UI.
fn imap_flag(name: &str) -> CmdResult<&'static str> {
    match name {
        "seen" => Ok("\\Seen"),
        "flagged" => Ok("\\Flagged"),
        _ => Err(format!("Unbekannte Markierung {name:?}.")),
    }
}

/// Marks messages read/unread or flagged/unflagged. Takes effect locally at
/// once; the server follows in the background.
#[tauri::command]
fn set_flag(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
    flag: String,
    on: bool,
) -> CmdResult<usize> {
    let changed = state
        .store
        .lock()
        .map_err(err)?
        .queue_flag(&ids, imap_flag(&flag)?, on)
        .map_err(err)?;
    if changed > 0 {
        schedule_flush(&app);
    }
    Ok(changed)
}

/// Marks every message of the given folders read (one server command per
/// folder).
#[tauri::command]
fn mark_folders_read(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_ids: Vec<i64>,
) -> CmdResult<usize> {
    let mut changed = 0;
    {
        let mut store = state.store.lock().map_err(err)?;
        for id in folder_ids {
            changed += store.queue_mark_folder_seen(id).map_err(err)?;
        }
    }
    if changed > 0 {
        schedule_flush(&app);
    }
    Ok(changed)
}

/// Empties a spam or trash folder for good.
#[tauri::command]
fn empty_folder(app: AppHandle, state: State<'_, AppState>, folder_id: i64) -> CmdResult<usize> {
    let removed = state
        .store
        .lock()
        .map_err(err)?
        .queue_empty_folder(folder_id)
        .map_err(|e| match e {
            halcyon_core::Error::Other(m) if m.contains("only spam") => {
                "Nur Spam und Papierkorb lassen sich leeren.".to_string()
            }
            e => e.to_string(),
        })?;
    if removed > 0 {
        schedule_flush(&app);
    }
    Ok(removed)
}

/// Moves messages to the trash (or deletes them for good if they are in the
/// trash already).
#[tauri::command]
fn delete_messages(app: AppHandle, state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<usize> {
    let deleted = state
        .store
        .lock()
        .map_err(err)?
        .queue_delete(&ids)
        .map_err(|e| match e {
            halcyon_core::Error::Other(m) if m.contains("trash") => {
                "Dieses Konto hat keinen Papierkorb-Ordner.".to_string()
            }
            e => e.to_string(),
        })?;
    if deleted > 0 {
        schedule_flush(&app);
    }
    Ok(deleted)
}

/// Moves messages to the junk folder of their account. The user asked for
/// it (banner of the phishing check); nothing moves on its own.
#[tauri::command]
fn move_to_junk(app: AppHandle, state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<usize> {
    let moved = state
        .store
        .lock()
        .map_err(err)?
        .queue_move_to_junk(&ids)
        .map_err(|e| match e {
            halcyon_core::Error::Other(m) if m.contains("junk") => {
                "Dieses Konto hat keinen Spam-Ordner.".to_string()
            }
            e => e.to_string(),
        })?;
    if moved > 0 {
        schedule_flush(&app);
    }
    Ok(moved)
}

/// "Ich kenne den Absender": a local note on the mail, nothing is sent.
#[tauri::command]
fn acknowledge_phishing(state: State<'_, AppState>, message_id: i64, on: bool) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .set_phishing_acknowledged(message_id, on)
        .map_err(err)
}

/// Sends queued local changes in the background. Calls while a run is active
/// make it run once more instead of starting a second one.
fn schedule_flush(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.flushing.swap(true, Ordering::SeqCst) {
        state.flush_again.store(true, Ordering::SeqCst);
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            app.state::<AppState>()
                .flush_again
                .store(false, Ordering::SeqCst);
            run_flush(&app).await;
            if !app
                .state::<AppState>()
                .flush_again
                .swap(false, Ordering::SeqCst)
            {
                break;
            }
        }
        app.state::<AppState>()
            .flushing
            .store(false, Ordering::SeqCst);
    });
}

async fn run_flush(app: &AppHandle) {
    let db_path = app.state::<AppState>().db_path.clone();
    let report = |email: &str, error: String| {
        let _ = app.emit(
            "sync",
            SyncUpdate::Failed {
                email: email.to_string(),
                error: format!("Änderung nicht übertragen: {error}"),
            },
        );
    };
    let mut store = match Store::open(&db_path) {
        Ok(s) => s,
        Err(e) => return report("", e.to_string()),
    };
    for account in store.accounts().unwrap_or_default() {
        if store
            .pending_ops(account.id)
            .map(|o| o.is_empty())
            .unwrap_or(true)
        {
            continue;
        }
        // The change stays queued; every click would be one more refused
        // login.
        let watchers = &app.state::<AppState>().watchers;
        if watchers.locked_out(account.id).is_some() {
            continue;
        }
        let credentials = match oauth::imap_credentials(&account).await {
            Ok(c) => c,
            Err(e) => {
                report(&account.email, e.to_string());
                continue;
            }
        };
        let result = async {
            let (mut session, caps) = imap::login(&account.imap, &credentials).await?;
            let sent = sync::flush_changes(&mut store, &mut session, &caps, account.id).await;
            let _ = session.logout().await;
            sent
        }
        .await;
        watchers.login_result(account.id, &result);
        match result {
            Ok(done) => report_refused(app, &account.email, done.refused),
            Err(e) => report(&account.email, e.to_string()),
        }
    }
}

/// Tells the user about changes the server would not take: the mail is back
/// or looks as before, and without a word that would seem like a bug.
pub(crate) fn report_refused(app: &AppHandle, email: &str, count: usize) {
    if count == 0 {
        return;
    }
    let what = match count {
        1 => "eine Änderung".to_string(),
        n => format!("{n} Änderungen"),
    };
    let _ = app.emit(
        "sync",
        SyncUpdate::Failed {
            email: email.to_string(),
            error: format!(
                "Der Server hat {what} (gelöscht, gelesen, markiert) nicht angenommen. \
                 Halcyon zeigt wieder den Stand des Servers."
            ),
        },
    );
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[tauri::command]
async fn brand_logo(state: State<'_, AppState>, domain: String) -> CmdResult<Option<BrandLogo>> {
    let domain = domain.trim().to_ascii_lowercase();
    if !brand::is_valid_domain(&domain) {
        return Ok(None);
    }

    let now = now_unix_secs();
    {
        let store = state.store.lock().map_err(err)?;
        if let Some(cached) = store.get_brand_logo(&domain, now).map_err(err)? {
            return Ok(match cached {
                CachedLogo::Hit(logo) => Some(logo),
                CachedLogo::Miss => None,
            });
        }
    }

    // Never ask a domain we know only from mail the phishing check flagged:
    // the request would tell the sender that the mail arrived. Nothing is
    // cached, so the logo comes once an ordinary mail from it arrives.
    if !state
        .store
        .lock()
        .map_err(err)?
        .may_fetch_brand_logo(&domain)
        .map_err(err)?
    {
        return Ok(None);
    }

    let _permit = state.logo_semaphore.acquire().await.map_err(err)?;
    // Re-check cache after acquiring semaphore in case another request resolved it.
    {
        let store = state.store.lock().map_err(err)?;
        if let Some(cached) = store
            .get_brand_logo(&domain, now_unix_secs())
            .map_err(err)?
        {
            return Ok(match cached {
                CachedLogo::Hit(logo) => Some(logo),
                CachedLogo::Miss => None,
            });
        }
    }

    let resolved = brand::resolve_logo(&domain)
        .await
        .map(|data_url| BrandLogo {
            data_url,
            bg: None,
            padded: true,
            scale: 1.0,
        });

    {
        let store = state.store.lock().map_err(err)?;
        store
            .save_brand_logo(&domain, resolved.as_ref(), now_unix_secs())
            .map_err(err)?;
    }

    Ok(resolved)
}

#[tauri::command]
fn save_brand_logo_appearance(
    state: State<'_, AppState>,
    domain: String,
    bg: Option<String>,
    padded: bool,
    scale: f32,
) -> CmdResult<()> {
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return Ok(());
    }
    let now = now_unix_secs();
    let store = state.store.lock().map_err(err)?;
    if let Some(CachedLogo::Hit(mut logo)) = store.get_brand_logo(&domain, now).map_err(err)? {
        logo.bg = bg;
        logo.padded = padded;
        logo.scale = scale;
        store
            .save_brand_logo(&domain, Some(&logo), now)
            .map_err(err)?;
    }
    Ok(())
}

/// Copies a one-time code; it leaves the clipboard again after a minute.
#[tauri::command]
async fn copy_secret(text: String) -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(move || {
        clipboard::copy_secret(text, clipboard::SECRET_TTL)
    })
    .await
    .map_err(err)?
    .map_err(err)
}

#[tauri::command]
fn clear_brand_logos(state: State<'_, AppState>) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .clear_brand_logos()
        .map_err(err)
}

// ----- cases ("Vorgänge") ---------------------------------------------------

/// Files new mail into cases in the background and tells the UI when cases
/// changed. Calls while a run is active lead to one more run afterwards.
pub(crate) fn schedule_link(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.linking.swap(true, Ordering::SeqCst) {
        state.link_again.store(true, Ordering::SeqCst);
        return;
    }
    let app = app.clone();
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut store = match Store::open(&db_path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "case linker cannot open the database");
                state.linking.store(false, Ordering::SeqCst);
                return;
            }
        };
        loop {
            state.link_again.store(false, Ordering::SeqCst);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            // One time only, first: the phishing check below uses the result.
            match store.recheck_senders(now) {
                Ok(0) => {}
                Ok(verified) => {
                    tracing::info!(verified, "senders of existing mail verified");
                    let _ = app.emit(
                        "mail-changed",
                        watch::MailChanged {
                            account_id: 0,
                            new_messages: 0,
                        },
                    );
                }
                Err(e) => tracing::warn!(error = %e, "checking existing senders failed"),
            }
            // One time only, before anything reads the verdicts: assess the
            // existing mail of the last weeks for phishing.
            match store.phishing_backfill(now) {
                Ok(Some(report)) => {
                    tracing::info!(?report, "phishing check of existing mail done");
                    if report.flagged > 0 {
                        let _ = app.emit(
                            "mail-changed",
                            watch::MailChanged {
                                account_id: 0,
                                new_messages: 0,
                            },
                        );
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "phishing check of existing mail failed"),
            }
            match linker::run(&mut store, now) {
                Ok(report) if report.changed() => {
                    tracing::info!(?report, "cases updated");
                    let _ = app.emit("cases-changed", ());
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "case linking failed"),
            }
            // The ledger runs after the linker so it can point at the case.
            match invoices::run(&mut store, now) {
                Ok(report) if report.changed() => {
                    tracing::info!(?report, "invoices updated");
                    let _ = app.emit("invoices-changed", ());
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "invoice pass failed"),
            }
            // Last: it reads what the linker and the ledger just decided.
            match halcyon_core::filing::run(&mut store, now) {
                Ok(report) if report.changed() => {
                    tracing::info!(?report, "filed mail marked read");
                    // Marked mail changed locally; the server follows.
                    if report.marked > 0 {
                        schedule_flush(&app);
                        let _ = app.emit(
                            "mail-changed",
                            watch::MailChanged {
                                account_id: 0,
                                new_messages: 0,
                            },
                        );
                    }
                    if report.settled_cases > 0 {
                        let _ = app.emit("cases-changed", ());
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "filing pass failed"),
            }
            if !state.link_again.load(Ordering::SeqCst) {
                break;
            }
        }
        state.linking.store(false, Ordering::SeqCst);
    });
}

#[tauri::command]
async fn cases(state: State<'_, AppState>) -> CmdResult<Vec<CaseView>> {
    state
        .store
        .lock()
        .map_err(err)?
        .list_cases(false)
        .map_err(err)
}

/// Sets a case's status from the card ("Erledigt", "Kein Vorgang").
#[tauri::command]
fn set_case_status(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
    status: String,
) -> CmdResult<()> {
    let status: CaseStatus = status.parse().map_err(err)?;
    state
        .store
        .lock()
        .map_err(err)?
        .set_case_status_by_user(id, status)
        .map_err(err)?;
    // The `$HalcyonDone` tags on the case's mails follow to the server.
    schedule_flush(&app);
    Ok(())
}

/// Whether mail Halcyon filed on its own is marked read.
#[tauri::command]
fn auto_mark_read(state: State<'_, AppState>) -> CmdResult<bool> {
    halcyon_core::filing::auto_mark_read(&*state.store.lock().map_err(err)?).map_err(err)
}

#[tauri::command]
fn set_auto_mark_read(state: State<'_, AppState>, enabled: bool) -> CmdResult<()> {
    halcyon_core::filing::set_auto_mark_read(&*state.store.lock().map_err(err)?, enabled)
        .map_err(err)
}

#[tauri::command]
fn record_interaction(
    state: State<'_, AppState>,
    message_id: i64,
    action: String,
) -> CmdResult<()> {
    let interaction: halcyon_core::store::Interaction = action.parse().map_err(err)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    state
        .store
        .lock()
        .map_err(err)?
        .record_interaction(message_id, interaction, now)
        .map_err(err)
}

#[tauri::command]
async fn sources(
    state: State<'_, AppState>,
) -> CmdResult<Vec<halcyon_core::sources::SourceRecord>> {
    state
        .store
        .lock()
        .map_err(err)?
        .list_sources(100)
        .map_err(err)
}

#[tauri::command]
fn set_source_mode(state: State<'_, AppState>, id: i64, mode: String) -> CmdResult<()> {
    let mode: halcyon_core::sources::SourceMode = mode.parse().map_err(err)?;
    state
        .store
        .lock()
        .map_err(err)?
        .set_source_mode(id, mode)
        .map_err(err)
}

#[tauri::command]
fn dismiss_source_anomaly(state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .dismiss_source_anomaly(id)
        .map_err(err)
}

#[tauri::command]
async fn remove_source(
    state: State<'_, AppState>,
    app: AppHandle,
    source_id: i64,
    as_junk: bool,
) -> Result<usize, String> {
    let role = if as_junk {
        FolderRole::Junk
    } else {
        FolderRole::Trash
    };
    let affected = state
        .store
        .lock()
        .map_err(err)?
        .remove_source_and_messages(source_id, role)
        .map_err(|e| match e {
            halcyon_core::Error::Other(m) if m.contains("trash") => {
                "Dieses Konto hat keinen Papierkorb-Ordner.".to_string()
            }
            halcyon_core::Error::Other(m) if m.contains("junk") => {
                "Dieses Konto hat keinen Spam-Ordner.".to_string()
            }
            e => e.to_string(),
        })?;
    let count = affected.len();
    if count > 0 {
        schedule_flush(&app);
    }
    let _ = app.emit("cases-changed", ());
    Ok(count)
}

// ----- invoices ("Rechnungen") ----------------------------------------------

/// Invoices of a calendar year (local time), or all of them, newest first.
#[tauri::command]
async fn invoices(state: State<'_, AppState>, year: Option<i32>) -> CmdResult<Vec<InvoiceRecord>> {
    state.store.lock().map_err(err)?.invoices(year).map_err(err)
}

/// Years that have invoices, newest first.
#[tauri::command]
async fn invoice_years(state: State<'_, AppState>) -> CmdResult<Vec<i32>> {
    state
        .store
        .lock()
        .map_err(err)?
        .invoice_years()
        .map_err(err)
}

#[tauri::command]
fn set_invoice_paid(state: State<'_, AppState>, id: i64, paid: bool) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .set_invoice_paid(id, paid)
        .map_err(err)
}

/// `kind: null` goes back to the account's kind.
#[tauri::command]
fn set_invoice_kind(state: State<'_, AppState>, id: i64, kind: Option<String>) -> CmdResult<()> {
    let kind: Option<AccountKind> = kind.map(|k| k.parse()).transpose().map_err(err)?;
    state
        .store
        .lock()
        .map_err(err)?
        .set_invoice_kind(id, kind)
        .map_err(err)
}

#[tauri::command]
async fn account_kinds(state: State<'_, AppState>) -> CmdResult<Vec<AccountKindInfo>> {
    state
        .store
        .lock()
        .map_err(err)?
        .account_kinds()
        .map_err(err)
}

#[tauri::command]
fn set_account_kind(state: State<'_, AppState>, account_id: i64, kind: String) -> CmdResult<()> {
    let kind: AccountKind = kind.parse().map_err(err)?;
    state
        .store
        .lock()
        .map_err(err)?
        .set_account_kind(account_id, kind)
        .map_err(err)
}

/// The downloads folder, where proof files and exports go.
fn download_dir() -> CmdResult<PathBuf> {
    directories::UserDirs::new()
        .and_then(|d| d.download_dir().map(|p| p.to_path_buf()))
        .ok_or_else(|| "Kein Download-Ordner gefunden.".to_string())
}

/// Writes the stored proof file of an invoice to the downloads folder and
/// shows it in the file manager, like [`save_attachment`]. The same file is
/// reused when it is already there, so opening twice does not litter.
#[tauri::command]
async fn open_invoice_file(state: State<'_, AppState>, id: i64) -> CmdResult<String> {
    let file = state
        .store
        .lock()
        .map_err(err)?
        .invoice_file(id)
        .map_err(err)?
        .ok_or("Zu dieser Rechnung ist kein Beleg gespeichert.")?;
    let dir = download_dir()?;
    let name = content::safe_file_name(&file.name);
    let same = dir.join(&name);
    let path = if std::fs::read(&same).is_ok_and(|existing| existing == file.data) {
        same
    } else {
        let path = unique_path(&dir, &name);
        std::fs::write(&path, &file.data).map_err(err)?;
        path
    };
    let _ = tauri_plugin_opener::reveal_item_in_dir(&path);
    Ok(path.display().to_string())
}

/// Exports the invoices of a year (proof files by private/business and an
/// overview CSV) into a new folder in the downloads folder.
#[tauri::command]
async fn export_invoices(state: State<'_, AppState>, year: i32) -> CmdResult<InvoiceExportReport> {
    let dir = download_dir()?;
    let db_path = state.db_path.clone();
    // Own connection: writing many files must not block the UI's queries.
    tauri::async_runtime::spawn_blocking(move || {
        let store = Store::open(&db_path).map_err(err)?;
        let report = invoices::export_year(&store, year, &dir).map_err(err)?;
        let _ = tauri_plugin_opener::reveal_item_in_dir(&report.path);
        Ok(report)
    })
    .await
    .map_err(err)?
}

// ----- assignments ("Für dich" or a bundle) and bundles ----------------------

/// Where each mail belongs: what the user assigned or the bundle chosen
/// automatically (`origin`), with its kind of mail and any reason it is
/// protected from being bundled.
#[tauri::command]
async fn placements(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> CmdResult<Vec<Placement>> {
    let db_path = state.db_path.clone();
    // Own connection: grouping a sender's mail must not block other queries.
    tauri::async_runtime::spawn_blocking(move || {
        Store::open(&db_path)
            .and_then(|store| store.placements(&message_ids, now_unix_secs()))
            .map_err(err)
    })
    .await
    .map_err(err)?
}

/// All mail of the sender grouped by kind, to show what "alle dieser Art"
/// would take along before the user confirms.
#[tauri::command]
async fn assignment_preview(
    state: State<'_, AppState>,
    message_id: i64,
    target: Target,
) -> CmdResult<AssignmentPreview> {
    let db_path = state.db_path.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Store::open(&db_path)
            .and_then(|store| store.assignment_preview(message_id, target, now_unix_secs()))
            .map_err(err)
    })
    .await
    .map_err(err)?
}

/// Records the assignment. `target` is `{ "kind": "for_you" }` or
/// `{ "kind": "bundle", "bundle": "<key>" }`: for the mail alone (no `kind_keys`) or for the
/// chosen kinds of its sender. Returns the ids for "Rückgängig".
#[tauri::command]
fn apply_assignment(
    app: AppHandle,
    state: State<'_, AppState>,
    message_id: i64,
    target: Target,
    kind_keys: Vec<String>,
    excluded_message_ids: Vec<i64>,
) -> CmdResult<Vec<i64>> {
    let ids = state
        .store
        .lock()
        .map_err(err)?
        .apply_assignment(
            message_id,
            target,
            &kind_keys,
            &excluded_message_ids,
            now_unix_secs(),
        )
        .map_err(err)?;
    assignments_changed(&app);
    Ok(ids)
}

#[tauri::command]
fn remove_assignment(app: AppHandle, state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .remove_assignment(id)
        .map_err(err)?;
    assignments_changed(&app);
    Ok(())
}

#[tauri::command]
async fn assignments(state: State<'_, AppState>) -> CmdResult<Vec<Assignment>> {
    state
        .store
        .lock()
        .map_err(err)?
        .list_assignments()
        .map_err(err)
}

/// All bundles in display order, `other` last.
#[tauri::command]
async fn bundles(state: State<'_, AppState>) -> CmdResult<Vec<Bundle>> {
    state.store.lock().map_err(err)?.bundles().map_err(err)
}

#[tauri::command]
fn create_bundle(app: AppHandle, state: State<'_, AppState>, name: String) -> CmdResult<Bundle> {
    let bundle = state
        .store
        .lock()
        .map_err(err)?
        .create_bundle(&name)
        .map_err(err)?;
    assignments_changed(&app);
    Ok(bundle)
}

/// Changes what is given; the rest stays. `position` is the index among the
/// bundles above `other`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn update_bundle(
    app: AppHandle,
    state: State<'_, AppState>,
    key: String,
    name: Option<String>,
    enabled: Option<bool>,
    presentation: Option<Presentation>,
    mark_read: Option<bool>,
    position: Option<usize>,
) -> CmdResult<Bundle> {
    let bundle = state
        .store
        .lock()
        .map_err(err)?
        .update_bundle(
            &key,
            &BundlePatch {
                name,
                enabled,
                presentation,
                mark_read,
                position,
            },
        )
        .map_err(err)?;
    assignments_changed(&app);
    Ok(bundle)
}

/// Deletes a custom bundle; what the user put into it moves to "Weitere Mails".
#[tauri::command]
fn delete_bundle(app: AppHandle, state: State<'_, AppState>, key: String) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .delete_bundle(&key)
        .map_err(err)?;
    assignments_changed(&app);
    Ok(())
}

/// Lists, "Heute" and the turn badges all depend on assignments and bundles.
fn assignments_changed(app: &AppHandle) {
    let _ = app.emit("cases-changed", ());
    let _ = app.emit(
        "mail-changed",
        watch::MailChanged {
            account_id: 0,
            new_messages: 0,
        },
    );
}

/// "Von dir als erledigt entfernt": hides this mail's conversation from "Heute"
/// until a new mail arrives in the thread.
#[tauri::command]
fn dismiss_turn(app: AppHandle, state: State<'_, AppState>, message_id: i64) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .dismiss_turn(message_id)
        .map_err(err)?;
    schedule_flush(&app);
    Ok(())
}

#[tauri::command]
fn restore_turn(app: AppHandle, state: State<'_, AppState>, message_id: i64) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .restore_turn(message_id)
        .map_err(err)?;
    schedule_flush(&app);
    Ok(())
}

#[derive(Serialize)]
struct MessageTurnInfo {
    message_id: i64,
    status: String,
    follow_up_due: bool,
    reason: String,
    confidence: f32,
}

#[tauri::command]
async fn thread_turns(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> CmdResult<Vec<MessageTurnInfo>> {
    let now = now_unix_secs();
    let pairs = state
        .store
        .lock()
        .map_err(err)?
        .assess_messages_turns(&message_ids, now)
        .map_err(err)?;
    Ok(pairs
        .into_iter()
        .map(|(message_id, t)| {
            let (status, follow_up_due) = match t.status {
                halcyon_core::turn::TurnStatus::NeedsYou => ("needs_you".to_string(), false),
                halcyon_core::turn::TurnStatus::Waiting { follow_up_due } => {
                    ("waiting".to_string(), follow_up_due)
                }
                halcyon_core::turn::TurnStatus::ReadingAlong => {
                    ("reading_along".to_string(), false)
                }
                halcyon_core::turn::TurnStatus::Done => ("done".to_string(), false),
            };
            MessageTurnInfo {
                message_id,
                status,
                follow_up_due,
                reason: t.reason,
                confidence: t.confidence,
            }
        })
        .collect())
}

/// Your own replies to the listed mail, so the list can show whole threads.
#[tauri::command]
async fn sent_replies(
    state: State<'_, AppState>,
    message_ids: Vec<String>,
) -> CmdResult<Vec<MessageSummary>> {
    let ids: Vec<String> = message_ids.into_iter().take(5_000).collect();
    state
        .store
        .lock()
        .map_err(err)?
        .sent_replies_to(&ids)
        .map_err(err)
}

/// The mail of a case, wherever it is stored.
#[tauri::command]
async fn messages_by_ids(
    state: State<'_, AppState>,
    ids: Vec<i64>,
) -> CmdResult<Vec<MessageSummary>> {
    let store = state.store.lock().map_err(err)?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids.into_iter().take(2_000) {
        if let Some(m) = store.message(id).map_err(err)? {
            out.push(m);
        }
    }
    Ok(out)
}

/// Why Halcyon could not start, for the window that says so.
#[derive(Clone, Serialize)]
struct StartupFailure {
    error: String,
    path: String,
}

struct StartupState {
    db_path: PathBuf,
    failure: Option<StartupFailure>,
}

/// Asked first by the front end: `Some` means the database could not be
/// opened, and the window shows that instead of the mail.
#[tauri::command]
fn startup_error(state: State<'_, StartupState>) -> Option<StartupFailure> {
    state.failure.clone()
}

fn default_db_path() -> PathBuf {
    if let Some(p) = std::env::var_os("HALCYON_DB") {
        return p.into();
    }
    directories::ProjectDirs::from("", "", "halcyon")
        .map(|d| d.data_dir().join("halcyon.db"))
        .unwrap_or_else(|| PathBuf::from("halcyon.db"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let db_path = default_db_path();
    let log = logfile::LogWriter::new(logfile::path_for(&db_path));
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("HALCYON_LOG").unwrap_or_else(|_| {
                "warn,halcyon_core=info,halcyon_desktop_lib=info,rustls_platform_verifier=off"
                    .into()
            }),
        )
        .with_ansi(false)
        .with_writer(move || log.clone())
        .init();
    // A crash in a background task would otherwise leave no trace.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(place = ?info.location(), "panic");
        default_hook(info);
    }));
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Halcyon starts");

    // Without its database Halcyon cannot work, but it still opens a window
    // that says what went wrong instead of vanishing (see `startup_error`).
    //
    // Only one Halcyon at a time: a second one could send a mail again that
    // the first is just sending. This plugin has to come first.
    let mut builder =
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }));
    let failure = match Store::open(&db_path) {
        Ok(store) => {
            builder = builder.manage(AppState {
                db_path: db_path.clone(),
                store: Mutex::new(store),
                syncing: AtomicBool::new(false),
                flushing: AtomicBool::new(false),
                flush_again: AtomicBool::new(false),
                watchers: watch::Watchers::default(),
                outbox: outbox::Outbox::default(),
                drafts: drafts::DraftSync::default(),
                dropped: attach::Dropped::default(),
                closing: safety::Closing::default(),
                logo_semaphore: tokio::sync::Semaphore::new(4),
                linking: AtomicBool::new(false),
                link_again: AtomicBool::new(false),
                verified_servers: Mutex::new(HashMap::new()),
            });
            None
        }
        Err(e) => {
            tracing::error!(error = %e, path = %db_path.display(), "cannot open the database");
            Some(StartupFailure {
                error: e.to_string(),
                path: db_path.display().to_string(),
            })
        }
    };

    builder
        .manage(StartupState { db_path, failure })
        .plugin(tauri_plugin_notification::init())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                safety::close_requested(window, api);
            }
            if let tauri::WindowEvent::DragDrop(event) = event {
                attach::on_drag(window, event);
            }
        })
        .setup(|app| {
            if app.try_state::<AppState>().is_none() {
                return Ok(());
            }
            // Live mail from the start: watchers per account and one full
            // sync to catch up on what arrived while the app was closed.
            watch::restart(app.handle());
            outbox::start(app.handle());
            drafts::start(app.handle());
            network::start(app.handle());
            safety::start_backups(app.handle());
            schedule_link(app.handle());
            begin_sync(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            startup_error,
            oauth_provider,
            oauth_sign_in,
            overview,
            messages,
            search,
            start_sync,
            list_accounts,
            discover_account,
            check_server,
            save_account,
            delete_account,
            message_content,
            trust_remote_sender,
            open_link,
            save_attachment,
            preview_image_attachment,
            set_flag,
            delete_messages,
            compose_reply,
            mark_folders_read,
            empty_folder,
            send_message,
            take_back,
            retry_outgoing,
            discard_outgoing,
            outbox_list,
            safety::prepare_close,
            safety::cancel_close,
            safety::close_app,
            safety::safety_info,
            safety::back_up_now,
            safety::recovery_key,
            safety::show_folder,
            safety::adopt_recovery_key,
            safety::restore_backup,
            safety::restart_app,
            brand_logo,
            save_brand_logo_appearance,
            clear_brand_logos,
            copy_secret,
            cases,
            set_case_status,
            auto_mark_read,
            set_auto_mark_read,
            record_interaction,
            sources,
            set_source_mode,
            dismiss_source_anomaly,
            remove_source,
            invoices,
            invoice_years,
            set_invoice_paid,
            set_invoice_kind,
            account_kinds,
            set_account_kind,
            open_invoice_file,
            export_invoices,
            thread_turns,
            dismiss_turn,
            restore_turn,
            mask_message_preview,
            messages_by_ids,
            attach::attach_file,
            attach::attach_dropped,
            attach::known_addresses,
            drafts::save_draft,
            drafts::discard_draft,
            drafts::drafts,
            drafts::edit_server_draft,
            inbox_since,
            sent_replies,
            placements,
            assignment_preview,
            apply_assignment,
            remove_assignment,
            assignments,
            bundles,
            create_bundle,
            update_bundle,
            delete_bundle,
            move_to_junk,
            acknowledge_phishing
        ])
        .run(tauri::generate_context!())
        .expect("error while running the Halcyon app");
}

#[cfg(test)]
mod tests {
    /// A mail is shown in a `srcdoc` frame, which inherits the window's
    /// policy on top of its own. Without `https:` here "Bilder laden" has no
    /// effect. The mail's own policy (`content::wrap_document`) keeps images
    /// blocked until the user allows them.
    #[test]
    fn the_window_lets_mails_load_images() {
        let config = include_str!("../tauri.conf.json");
        let images = config
            .split("img-src ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap();
        assert!(images.split(' ').any(|source| source == "https:"));
    }
}
