//! Pulls folders and message headers from the server into the local store.
//!
//! Two-way: local changes (read, flagged, deleted) are queued in the store
//! and sent first; then each folder brings in new messages, removes messages
//! deleted or moved elsewhere, and takes over flag changes made on other
//! devices – with CONDSTORE only the changed ones, otherwise all flags.

use crate::Result;
use crate::imap::{self, Capabilities, Credentials, ImapSession, is_refusal, store_flags};
use crate::model::{Account, FolderRole, PendingChange};
use crate::store::Store;

/// Messages fetched per round trip.
const FETCH_CHUNK: usize = 250;

/// Content of messages from this many days is downloaded during sync;
/// older messages are fetched when opened.
const PREFETCH_DAYS: i64 = 90;
/// See `prefetch_days_for`.
pub const TRASH_PREFETCH_DAYS: i64 = 30;
/// Larger messages (usually because of attachments) are fetched on demand.
const PREFETCH_MAX_SIZE: u32 = 2 * 1024 * 1024;
/// Upper bounds for one round trip of content downloads.
const BODY_BATCH_BYTES: u64 = 8 * 1024 * 1024;
const BODY_BATCH_MESSAGES: usize = 50;
/// Invoice and order mail older than the prefetch window is downloaded too
/// (the ledger and the order linker need its text), but only this many mails
/// per folder and sync run, newest first. A first sync stays quick and later
/// runs continue where the last one stopped, since fetched mail drops out of
/// the candidates.
const LEDGER_BACKFILL_PER_RUN: usize = 200;

#[derive(Debug)]
pub enum SyncEvent<'a> {
    FolderStarted {
        path: &'a str,
        new_messages: usize,
    },
    Progress {
        path: &'a str,
        done: usize,
        total: usize,
    },
    /// The server changed UIDVALIDITY, so the folder is downloaded again.
    FolderReset {
        path: &'a str,
    },
    FolderFailed {
        path: &'a str,
        error: &'a crate::Error,
    },
    /// Message content downloaded in the background.
    Bodies {
        path: &'a str,
        done: usize,
        total: usize,
    },
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub folders: usize,
    pub new_messages: usize,
    pub bodies: usize,
    /// Local changes sent to the server.
    pub changes_sent: usize,
    /// Local changes the server refused for good; its state counts again.
    pub changes_refused: usize,
    /// Messages removed because they are gone from the server.
    pub removed: usize,
    /// Messages whose flags changed on the server.
    pub flags_updated: usize,
    pub failed_folders: Vec<(String, String)>,
}

/// Syncs one account. Errors in single folders are reported through
/// `on_event` and the report; only connection and login errors abort.
pub async fn sync_account(
    store: &mut Store,
    account: &Account,
    credentials: &Credentials,
    mut on_event: impl FnMut(SyncEvent<'_>),
) -> Result<SyncReport> {
    let (mut session, caps) = imap::login(&account.imap, credentials).await?;
    tracing::debug!(account = %account.email, ?caps, "logged in");

    // Local changes first, so the flag sync below cannot undo them.
    let flushed = flush_changes(store, &mut session, &caps, account.id).await?;

    let remote = imap::list_folders(&mut session).await?;
    // Every account has an inbox. An empty list is a server hiccup, and
    // taking it at its word would drop all local mail of the account.
    if remote.is_empty() {
        return Err(crate::Error::Other("the server listed no folders".into()));
    }
    let paths: Vec<String> = remote.iter().map(|f| f.path.clone()).collect();
    store.retain_folders(account.id, &paths)?;

    let mut report = SyncReport {
        changes_sent: flushed.sent,
        changes_refused: flushed.refused,
        ..SyncReport::default()
    };
    for rf in &remote {
        let folder = store.upsert_folder(
            account.id,
            &rf.path,
            rf.delimiter.as_deref(),
            rf.role,
            rf.selectable,
        )?;
        // Virtual folders (Gmail's "All Mail", "Starred") only duplicate
        // messages that already live in real folders.
        if !folder.selectable || matches!(folder.role, Some(FolderRole::All | FolderRole::Flagged))
        {
            continue;
        }
        report.folders += 1;
        let prefetch_days = prefetch_days_for(folder.role);
        match sync_folder(
            store,
            &mut session,
            &caps,
            folder.id,
            &rf.path,
            prefetch_days,
            &mut on_event,
        )
        .await
        {
            Ok(r) => {
                report.new_messages += r.new_messages;
                report.bodies += r.bodies;
                report.removed += r.removed;
                report.flags_updated += r.flags_updated;
            }
            Err(e) => {
                on_event(SyncEvent::FolderFailed {
                    path: &rf.path,
                    error: &e,
                });
                report.failed_folders.push((rf.path.clone(), e.to_string()));
                // On a broken connection every other folder fails too.
                if !is_refusal(&e) {
                    break;
                }
            }
        }
    }

    let _ = session.logout().await;
    Ok(report)
}

/// What a mailbox looked like when it was selected; anything that arrives or
/// disappears afterwards changes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    exists: u32,
    uid_next: Option<u32>,
}

impl From<&async_imap::types::Mailbox> for Seen {
    fn from(mailbox: &async_imap::types::Mailbox) -> Self {
        Seen {
            exists: mailbox.exists,
            uid_next: mailbox.uid_next,
        }
    }
}

#[derive(Default)]
struct FolderResult {
    seen: Seen,
    new_messages: usize,
    bodies: usize,
    removed: usize,
    flags_updated: usize,
}

async fn sync_folder(
    store: &mut Store,
    session: &mut ImapSession,
    caps: &Capabilities,
    folder_id: i64,
    path: &str,
    prefetch_days: i64,
    on_event: &mut impl FnMut(SyncEvent<'_>),
) -> Result<FolderResult> {
    // Always a read-write SELECT: EXAMINE reports no PERMANENTFLAGS, so the
    // keyword capability could not be learned from it.
    let mailbox = if caps.condstore {
        session.select_condstore(path).await?
    } else {
        session.select(path).await?
    };
    store.set_folder_keywords(folder_id, imap::allows_keywords(&mailbox.permanent_flags))?;
    // Servers without UIDVALIDITY violate RFC 3501; treat them as constant.
    if store.set_uid_validity(folder_id, mailbox.uid_validity.unwrap_or(0))? {
        on_event(SyncEvent::FolderReset { path });
    }
    let folder = store
        .folder_by_id(folder_id)?
        .ok_or_else(|| crate::Error::Other(format!("folder {path} vanished")))?;
    let last_seen = folder.last_seen_uid;
    let mut result = FolderResult {
        seen: Seen::from(&mailbox),
        ..FolderResult::default()
    };
    let mut flags_complete = true;
    let mut restore: Vec<u32> = Vec::new();

    // Changes to messages we already have: deletions and flags.
    if last_seen > 0 {
        let existing: std::collections::HashSet<u32> = if mailbox.exists == 0 {
            Default::default()
        } else {
            imap::search(session, "ALL").await?
        };
        result.removed = store.delete_missing(folder_id, &existing, last_seen)?;
        restore = store.missing_locally(folder_id, &existing, last_seen)?;
        if !restore.is_empty() {
            // Another connection may just have deleted them on the server;
            // NOOP brings this session up to date before asking again.
            session.noop().await?;
            restore = imap::search(session, &format!("UID {}", uid_set(&restore)))
                .await?
                .into_iter()
                .filter(|uid| *uid <= last_seen)
                .collect();
        }

        let unchanged = caps.condstore
            && folder.highest_modseq.is_some()
            && folder.highest_modseq == mailbox.highest_modseq;
        if mailbox.exists > 0 && !unchanged {
            let query = match (caps.condstore, folder.highest_modseq) {
                (true, Some(modseq)) => format!("(UID FLAGS) (CHANGEDSINCE {modseq})"),
                _ => "(UID FLAGS)".to_string(),
            };
            let (messages, refusal) =
                imap::fetch(session, &format!("1:{last_seen}"), &query).await?;
            // Flags can wait for the next sync; new mail must not.
            if let Some(e) = refusal {
                tracing::warn!(folder = folder_id, error = %e, "the server refused flags");
                flags_complete = false;
            }
            let flags: Vec<(u32, Vec<String>)> = messages
                .into_iter()
                .filter(|m| m.uid <= last_seen)
                .map(|m| (m.uid, m.flags))
                .collect();
            result.flags_updated = store.apply_server_flags(folder_id, &flags)?;
        }
    }
    if mailbox.exists == 0 {
        on_event(SyncEvent::FolderStarted {
            path,
            new_messages: 0,
        });
        store.set_highest_modseq(folder_id, mailbox.highest_modseq)?;
        return Ok(result);
    }
    // "n:*" always matches the highest UID, even if it is below n.
    let mut uids: Vec<u32> = imap::search(session, &format!("UID {}:*", last_seen + 1))
        .await?
        .into_iter()
        .filter(|&uid| uid > last_seen)
        .chain(restore)
        .collect();
    // Newest first, so the user sees recent mail while older mail loads.
    uids.sort_unstable_by(|a, b| b.cmp(a));
    on_event(SyncEvent::FolderStarted {
        path,
        new_messages: uids.len(),
    });

    let mut done = 0;
    for chunk in uids.chunks(FETCH_CHUNK) {
        // One the server cannot deliver now is asked for again by the next
        // sync, see `missing_locally`.
        let headers = imap::fetch_headers(session, chunk).await?;
        result.new_messages += headers.len();
        store.insert_messages(folder_id, &headers)?;
        done += chunk.len();
        on_event(SyncEvent::Progress {
            path,
            done,
            total: uids.len(),
        });
    }
    if let Some(&max) = uids.first() {
        store.mark_synced_up_to(folder_id, max)?;
    }
    // Only now: if anything above failed, the next sync asks for the same
    // changes again.
    if flags_complete {
        store.set_highest_modseq(folder_id, mailbox.highest_modseq)?;
    }

    result.bodies =
        prefetch_bodies(store, session, folder_id, path, prefetch_days, on_event).await?;
    result.bodies += backfill_ledger_bodies(store, session, &folder, on_event).await?;
    Ok(result)
}

/// What became of the queued local changes.
#[derive(Clone, Copy, Debug, Default)]
pub struct FlushReport {
    pub sent: usize,
    /// Refused so often that they were given up.
    pub refused: usize,
}

/// Sends queued local changes of one account. A change the server refuses is
/// tried again on later syncs (a few times); a broken connection ends the run
/// without counting against any change.
pub async fn flush_changes(
    // `&mut` although only reading and writing rows: it keeps the future
    // `Send` (a shared reference would need the connection to be `Sync`).
    store: &mut Store,
    session: &mut ImapSession,
    caps: &Capabilities,
    account_id: i64,
) -> Result<FlushReport> {
    let ops = store.pending_ops(account_id)?;
    let mut report = FlushReport::default();
    let mut selected: Option<String> = None;
    let mut uid_validity = 0;
    let mut keywords_ok = false;
    for op in ops {
        if selected.as_deref() != Some(op.folder_path.as_str()) {
            selected = None;
            let mailbox = match session.select(&op.folder_path).await {
                Ok(m) => m,
                // The folder is gone or locked: that must not hold up the
                // changes in other folders.
                Err(e) => {
                    refused(store, &mut report, op.id, e.into())?;
                    continue;
                }
            };
            uid_validity = mailbox.uid_validity.unwrap_or(0);
            keywords_ok = imap::allows_keywords(&mailbox.permanent_flags);
            if let Some(folder) = store.folder_by_path(account_id, &op.folder_path)? {
                store.set_folder_keywords(folder.id, keywords_ok)?;
            }
            selected = Some(op.folder_path.clone());
        }
        // The server numbered the folder anew: this UID may be a different
        // message now. The change is lost, but no other mail gets hurt.
        if op.uid_validity.is_some_and(|v| v != uid_validity) {
            tracing::warn!(op = op.id, "folder was renumbered, change dropped");
            store.complete_op(op.id)?;
            report.refused += 1;
            continue;
        }
        // Queued while the folder still seemed to allow keywords; the server
        // would answer NO and the op would burn its retries for nothing.
        if op.change.is_keyword() && !keywords_ok {
            store.complete_op(op.id)?;
            continue;
        }
        match apply_change(session, caps, op.uid, &op.change).await {
            Ok(Applied::Fully) => {
                store.complete_op(op.id)?;
                report.sent += 1;
            }
            Ok(Applied::CopiedOnly) => {
                store.complete_op(op.id)?;
                report.refused += 1;
            }
            Err(e) => refused(store, &mut report, op.id, e)?,
        }
    }
    Ok(report)
}

/// Books a failed change; an error that is not the server's refusal ends the
/// run.
fn refused(store: &mut Store, report: &mut FlushReport, op_id: i64, e: crate::Error) -> Result<()> {
    if !is_refusal(&e) {
        return Err(e);
    }
    tracing::warn!(op = op_id, error = %e, "the server refused a change");
    if store.reject_op(op_id, &e.to_string())? {
        report.refused += 1;
    }
    Ok(())
}

enum Applied {
    Fully,
    /// Moved by copying, but the server would not delete the original. Not
    /// tried again, because every try would add one more copy.
    CopiedOnly,
}

async fn apply_change(
    session: &mut ImapSession,
    caps: &Capabilities,
    uid: u32,
    change: &PendingChange,
) -> Result<Applied> {
    let uid = uid.to_string();
    match change {
        PendingChange::AddFlag(flag) => {
            store_flags(session, &uid, &format!("+FLAGS.SILENT ({flag})")).await?;
        }
        PendingChange::RemoveFlag(flag) => {
            store_flags(session, &uid, &format!("-FLAGS.SILENT ({flag})")).await?;
        }
        PendingChange::MoveTo(target) => {
            if caps.r#move {
                session.uid_mv(&uid, target).await?;
            } else {
                session.uid_copy(&uid, target).await?;
                match delete_uids(session, caps, &uid).await {
                    Err(e) if is_refusal(&e) => {
                        tracing::warn!(error = %e, "copied, but the original stays");
                        return Ok(Applied::CopiedOnly);
                    }
                    done => done?,
                }
            }
        }
        PendingChange::Expunge => delete_uids(session, caps, &uid).await?,
        PendingChange::MarkAllSeen => {
            store_flags(session, &format!("1:{uid}"), "+FLAGS.SILENT (\\Seen)").await?;
        }
        PendingChange::EmptyUpTo => delete_uids(session, caps, &format!("1:{uid}")).await?,
    }
    Ok(Applied::Fully)
}

/// Deletes the messages of a UID set for good – and only those. Without
/// UIDPLUS a server can only expunge everything marked deleted, including
/// what another program marked and still shows; that mark is taken off for
/// the moment and put back. If the connection breaks in between, those mails
/// lose their mark but nothing else.
pub(crate) async fn delete_uids(
    session: &mut ImapSession,
    caps: &Capabilities,
    set: &str,
) -> Result<()> {
    if caps.uidplus {
        store_flags(session, set, "+FLAGS.SILENT (\\Deleted)").await?;
        return imap::expunge(session, Some(set)).await;
    }
    let others: Vec<u32> = imap::search(session, &format!("DELETED NOT UID {set}"))
        .await?
        .into_iter()
        .collect();
    let others = uid_set(&others);
    if !others.is_empty() {
        store_flags(session, &others, "-FLAGS.SILENT (\\Deleted)").await?;
    }
    let deleted = async {
        store_flags(session, set, "+FLAGS.SILENT (\\Deleted)").await?;
        imap::expunge(session, None).await
    }
    .await;
    // Also after a refusal: the marks belong to the other program.
    if !others.is_empty() && deleted.as_ref().err().is_none_or(is_refusal) {
        store_flags(session, &others, "+FLAGS.SILENT (\\Deleted)").await?;
    }
    deleted
}

/// How far back bodies are downloaded ahead of time. Trash only gets recent
/// mail: a mail deleted on another device before it was synced (a delivery
/// notice, say) still has to be readable by the case linker, but an old
/// trash folder is not worth the traffic.
fn prefetch_days_for(role: Option<FolderRole>) -> i64 {
    if role == Some(FolderRole::Trash) {
        TRASH_PREFETCH_DAYS
    } else {
        PREFETCH_DAYS
    }
}

/// Downloads the content of recent messages that do not have it yet.
async fn prefetch_bodies(
    store: &mut Store,
    session: &mut ImapSession,
    folder_id: i64,
    path: &str,
    days: i64,
    on_event: &mut impl FnMut(SyncEvent<'_>),
) -> Result<usize> {
    let since = unix_now() - days * 24 * 3600;
    let missing = store.messages_without_body(folder_id, since, PREFETCH_MAX_SIZE, usize::MAX)?;
    if missing.is_empty() {
        return Ok(0);
    }
    let sizes = store.message_sizes(&missing.iter().map(|(id, _)| *id).collect::<Vec<_>>())?;
    let total = missing.len();
    let mut done = 0;
    for batch in size_batches(&missing, &sizes) {
        let uids: Vec<u32> = batch.iter().map(|(_, uid)| *uid).collect();
        let fetched = imap::fetch_bodies(session, &uids).await?;
        for (uid, raw) in fetched {
            if let Some((id, _)) = batch.iter().find(|(_, u)| *u == uid) {
                store.store_body(*id, &raw)?;
            }
        }
        done += batch.len();
        on_event(SyncEvent::Bodies { path, done, total });
    }
    Ok(done)
}

/// Downloads content of older mail whose subject marks it as an invoice or
/// an order step, so the ledger and the order linker can see it. Reaches back
/// as far as the ledger does and accepts as large a message as it would keep
/// as proof. Junk, drafts and the user's own mail are of no use there, and
/// trash keeps its short window.
async fn backfill_ledger_bodies(
    store: &mut Store,
    session: &mut ImapSession,
    folder: &crate::model::Folder,
    on_event: &mut impl FnMut(SyncEvent<'_>),
) -> Result<usize> {
    let days = match folder.role {
        Some(FolderRole::Junk | FolderRole::Drafts | FolderRole::Sent) => return Ok(0),
        Some(FolderRole::Trash) => TRASH_PREFETCH_DAYS,
        _ => crate::invoices::SCAN_WINDOW_SECS / 86_400,
    };
    let since = unix_now() - days * 24 * 3600;
    let max_size = u32::try_from(crate::invoices::MAX_FILE_BYTES).unwrap_or(u32::MAX);
    let missing =
        store.ledger_body_candidates(folder.id, since, max_size, LEDGER_BACKFILL_PER_RUN)?;
    if missing.is_empty() {
        return Ok(0);
    }
    let sizes = store.message_sizes(&missing.iter().map(|(id, _)| *id).collect::<Vec<_>>())?;
    let total = missing.len();
    let mut done = 0;
    for batch in size_batches(&missing, &sizes) {
        let uids: Vec<u32> = batch.iter().map(|(_, uid)| *uid).collect();
        let fetched = imap::fetch_bodies(session, &uids).await?;
        for (uid, raw) in fetched {
            if let Some((id, _)) = batch.iter().find(|(_, u)| *u == uid) {
                store.store_body(*id, &raw)?;
            }
        }
        done += batch.len();
        on_event(SyncEvent::Bodies {
            path: &folder.path,
            done,
            total,
        });
    }
    Ok(done)
}

/// Splits messages into round trips of bounded size and count.
fn size_batches<'a>(
    messages: &'a [(i64, u32)],
    sizes: &std::collections::HashMap<i64, u32>,
) -> Vec<&'a [(i64, u32)]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0u64;
    for (i, (id, _)) in messages.iter().enumerate() {
        let size = u64::from(sizes.get(id).copied().unwrap_or(0));
        if i > start && (bytes + size > BODY_BATCH_BYTES || i - start >= BODY_BATCH_MESSAGES) {
            batches.push(&messages[start..i]);
            start = i;
            bytes = 0;
        }
        bytes += size;
    }
    if start < messages.len() {
        batches.push(&messages[start..]);
    }
    batches
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The answer to ending an IDLE comes at once, or the connection is dead.
const IDLE_END_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long one IDLE lasts before it is renewed. RFC 2177 asks clients to
/// re-issue IDLE at least every 29 minutes; many NAT routers drop idle TCP
/// connections much sooner, so stay well below.
pub const IDLE_RENEW: std::time::Duration = std::time::Duration::from_secs(9 * 60);

/// Waits on the selected mailbox until the server reports a change or
/// `timeout` passes. Returns the session for further use and whether
/// something changed.
pub async fn idle_wait(
    session: ImapSession,
    timeout: std::time::Duration,
) -> Result<(ImapSession, bool)> {
    use async_imap::extensions::idle::IdleResponse;

    let mut handle = session.idle();
    // Silence is normal here, but must stay below the stall limit.
    let timeout = timeout.min(imap::STALL_TIMEOUT - IDLE_END_TIMEOUT);
    handle.init().await?;
    let (wait, _stop) = handle.wait_with_timeout(timeout);
    let response = wait.await?;
    let session = tokio::time::timeout(IDLE_END_TIMEOUT, handle.done())
        .await
        .map_err(|_| crate::Error::Other("the server stopped answering".into()))??;
    // Mail that arrives just before or after the wait is announced here and
    // nowhere else.
    let late = drain_news(&session);
    Ok((
        session,
        late || matches!(response, IdleResponse::NewData(_)),
    ))
}

/// Empties the queue of unsolicited responses and tells whether one of them
/// announced a change. The queue is bounded: a long-lived session must empty
/// it, or later announcements are dropped.
fn drain_news(session: &ImapSession) -> bool {
    use async_imap::types::UnsolicitedResponse as U;
    let mut news = false;
    while let Ok(response) = session.unsolicited_responses.try_recv() {
        news |= matches!(response, U::Exists(_) | U::Expunge(_));
    }
    news
}

/// Selects the inbox for [`idle_wait`] and tells whether it changed since
/// `seen`. While other folders are checked the server says nothing about the
/// inbox, and IDLE only reports what happens from now on: without this look,
/// mail that arrived in between would wait for the next change.
pub async fn return_to_inbox(session: &mut ImapSession, path: &str, seen: Seen) -> Result<bool> {
    let mailbox = session.examine(path).await?;
    // Covered by the comparison.
    drain_news(session);
    Ok(Seen::from(&mailbox) != seen)
}

/// Result of a quick inbox sync.
#[derive(Debug, Default)]
pub struct InboxReport {
    pub new_messages: usize,
    pub removed: usize,
    pub flags_updated: usize,
    /// See [`SyncReport::changes_refused`].
    pub changes_refused: usize,
    /// The inbox as this sync found it, for [`return_to_inbox`].
    pub seen: Seen,
}

/// Brings only the inbox up to date: sends queued changes, then fetches new
/// messages, flag changes and deletions of the inbox. Used after IDLE
/// reported a change, so new mail shows up within seconds.
///
/// Returns `None` if the account was never fully synced (no inbox known
/// yet); callers then run [`sync_account`].
pub async fn sync_inbox(
    store: &mut Store,
    session: &mut ImapSession,
    caps: &Capabilities,
    account: &Account,
) -> Result<Option<InboxReport>> {
    let flushed = flush_changes(store, session, caps, account.id).await?;
    let Some(inbox) = store
        .folders(account.id)?
        .into_iter()
        .find(|f| f.role == Some(FolderRole::Inbox))
    else {
        return Ok(None);
    };
    let r = sync_folder(
        store,
        session,
        caps,
        inbox.id,
        &inbox.path,
        PREFETCH_DAYS,
        &mut |_| {},
    )
    .await?;
    Ok(Some(InboxReport {
        new_messages: r.new_messages,
        removed: r.removed,
        flags_updated: r.flags_updated,
        changes_refused: flushed.refused,
        seen: r.seen,
    }))
}

/// Checks every other folder with a cheap STATUS and syncs those that
/// changed. IDLE watches only one mailbox, and providers file new mail
/// elsewhere too (web.de's "Unbekannt", server-side filters into "Promo", …).
///
/// Leaves no mailbox selected; callers select the inbox again before IDLE.
pub async fn sync_changed_folders(
    store: &mut Store,
    session: &mut ImapSession,
    caps: &Capabilities,
    account: &Account,
) -> Result<InboxReport> {
    let mut report = InboxReport::default();
    for folder in store.folders(account.id)? {
        if !folder.selectable
            || matches!(
                folder.role,
                Some(FolderRole::Inbox | FolderRole::All | FolderRole::Flagged | FolderRole::Trash)
            )
        {
            continue;
        }
        let status = match session
            .status(&folder.path, "(UIDNEXT MESSAGES UIDVALIDITY)")
            .await
        {
            Ok(s) => s,
            // A folder deleted on the server meanwhile; the next full sync
            // removes it locally.
            Err(async_imap::error::Error::No(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        let local_count = store.message_count(folder.id)? as u32;
        let has_new = status
            .uid_next
            .is_some_and(|next| next > folder.last_seen_uid + 1);
        let changed = has_new
            || status.exists != local_count
            || status.uid_validity.is_some() && status.uid_validity != folder.uid_validity;
        if !changed {
            continue;
        }
        let prefetch_days = prefetch_days_for(folder.role);
        let r = sync_folder(
            store,
            session,
            caps,
            folder.id,
            &folder.path,
            prefetch_days,
            &mut |_| {},
        )
        .await;
        let r = match r {
            Ok(r) => r,
            // One folder the server will not open must not cost the live
            // connection, or no new mail would arrive at all.
            Err(e) if is_refusal(&e) => {
                tracing::warn!(folder = folder.id, error = %e, "the server refused a folder");
                continue;
            }
            Err(e) => return Err(e),
        };
        report.new_messages += r.new_messages;
        report.removed += r.removed;
        report.flags_updated += r.flags_updated;
    }
    Ok(report)
}

/// The inbox's server path for an account, if known.
pub fn inbox_path(store: &Store, account_id: i64) -> Result<Option<String>> {
    Ok(store
        .folders(account_id)?
        .into_iter()
        .find(|f| f.role == Some(FolderRole::Inbox))
        .map(|f| f.path))
}

/// Downloads one complete message (e.g. when an old or large message is
/// opened). Takes no store, so callers can hold their database connection
/// only briefly around it.
pub async fn download_message(
    account: &Account,
    credentials: &Credentials,
    folder_path: &str,
    uid: u32,
) -> Result<Vec<u8>> {
    let (mut session, _) = imap::login(&account.imap, credentials).await?;
    session.examine(folder_path).await?;
    let raw = imap::fetch_body(&mut session, uid).await?;
    let _ = session.logout().await;
    raw.ok_or_else(|| crate::Error::Other("the message no longer exists on the server".into()))
}

/// Compresses UIDs into an IMAP sequence set: `[9, 3, 4, 5, 1]` → `1,3:5,9`.
pub(crate) fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts = Vec::new();
    let mut iter = sorted.into_iter().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.peek() == Some(&(end + 1)) {
            end = iter.next().unwrap();
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::uid_set;

    #[test]
    fn uid_sets_are_compressed() {
        assert_eq!(uid_set(&[9, 3, 4, 5, 1]), "1,3:5,9");
        assert_eq!(uid_set(&[7]), "7");
        assert_eq!(uid_set(&[2, 2, 1]), "1:2");
    }

    #[test]
    fn batches_respect_size_and_count() {
        let msgs: Vec<(i64, u32)> = (1..=5).map(|i| (i, i as u32)).collect();
        let mut sizes = std::collections::HashMap::new();
        sizes.insert(1, 5 * 1024 * 1024);
        sizes.insert(2, 5 * 1024 * 1024);
        sizes.insert(3, 100);
        sizes.insert(4, 100);
        sizes.insert(5, 100);
        let b = super::size_batches(&msgs, &sizes);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].len(), 1);
        assert_eq!(b[1].len(), 4);
        assert!(super::size_batches(&[], &sizes).is_empty());
    }
}
