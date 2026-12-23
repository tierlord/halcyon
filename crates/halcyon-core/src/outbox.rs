//! Delivery of the outbox, one message at a time.
//!
//! A message stays in the database until the server has taken it *and* its
//! copy is in the sent folder. A missing network is no failure: such messages
//! are tried again for days, and only what the server refuses for good (or
//! what waited too long) is handed back to the user as failed. Front ends
//! show the outbox (see [`Store::outbox`]), so nothing waits unseen.

use serde::Serialize;

use crate::imap::Credentials;
use crate::model::{Account, FolderRole};
use crate::send;
use crate::store::{Interaction, OutboxItem, Store};
use crate::{Error, Result, oauth};

/// Longest pause between two attempts.
const MAX_RETRY_PAUSE: i64 = 15 * 60;
/// After this long without success the user has to decide.
const GIVE_UP_AFTER: i64 = 2 * 24 * 3600;
/// Longest pause between two attempts to file the sent copy.
const MAX_COPY_PAUSE: i64 = 60 * 60;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OutboxEvent {
    Sending {
        id: i64,
        subject: String,
    },
    Sent {
        id: i64,
        subject: String,
    },
    Retrying {
        id: i64,
        subject: String,
        error: String,
        retry_in: i64,
    },
    Failed {
        id: i64,
        subject: String,
        error: String,
    },
    /// Sent, but the copy for the sent folder is not there yet; it is tried
    /// again.
    SentCopyDelayed {
        id: i64,
        error: String,
    },
    /// Delivered and filed; the message left the outbox.
    Filed {
        id: i64,
    },
}

/// Where the passwords or tokens come from: the keychain, or a test.
pub trait CredentialSource: Sync {
    /// `None`: nothing is stored for this account's outgoing server.
    fn smtp(&self, account: &Account) -> impl Future<Output = Result<Option<Credentials>>> + Send;
    fn imap(&self, account: &Account) -> impl Future<Output = Result<Credentials>> + Send;
}

/// The system keychain (and the provider, for OAuth accounts).
pub struct Keychain;

impl CredentialSource for Keychain {
    fn smtp(&self, account: &Account) -> impl Future<Output = Result<Option<Credentials>>> + Send {
        oauth::smtp_credentials(account)
    }

    fn imap(&self, account: &Account) -> impl Future<Output = Result<Credentials>> + Send {
        oauth::imap_credentials(account)
    }
}

/// 30 s, 1 min, 2 min, … up to `max`.
fn pause(attempts: u32, max: i64) -> i64 {
    (30_i64 << attempts.saturating_sub(1).min(10)).min(max)
}

/// Does the next due piece of work. Returns whether there was any, so callers
/// can go on until the outbox rests.
pub async fn step(
    // `&mut` keeps the future `Send` (the connection is not `Sync`).
    store: &mut Store,
    credentials: &impl CredentialSource,
    now: i64,
    mut emit: impl FnMut(OutboxEvent) + Send,
) -> Result<bool> {
    if let Some(item) = store.claim_due_outgoing(now)? {
        deliver(store, credentials, item, now, &mut emit).await?;
        return Ok(true);
    }
    if let Some(item) = store.claim_due_copy(now)? {
        file_copy(store, credentials, item, now, &mut emit).await?;
        return Ok(true);
    }
    Ok(false)
}

fn account_of(store: &Store, item: &OutboxItem) -> Result<Option<Account>> {
    Ok(store
        .accounts()?
        .into_iter()
        .find(|a| a.id == item.account_id))
}

async fn deliver(
    store: &mut Store,
    credentials: &impl CredentialSource,
    item: OutboxItem,
    now: i64,
    emit: &mut (impl FnMut(OutboxEvent) + Send),
) -> Result<()> {
    let subject = item.subject.clone();
    emit(OutboxEvent::Sending {
        id: item.id,
        subject: subject.clone(),
    });
    let result = match account_of(store, &item)? {
        Some(account) => hand_over(&account, credentials, &item).await,
        None => Err(send::DeliveryError {
            message: "Konto nicht gefunden".into(),
            permanent: true,
        }),
    };
    match result {
        Ok(()) => {
            delivered(store, item.id, now).await?;
            if let Some(original) = item.draft.reply_to_local_id {
                let noted = store
                    .queue_flag(&[original], "\\Answered", true)
                    // Counted only now: a send that was undone or failed is
                    // no reply.
                    .and_then(|_| store.record_interaction(original, Interaction::Reply, now));
                if let Err(e) = noted {
                    tracing::warn!(error = %e, "cannot mark the original answered");
                }
            }
            emit(OutboxEvent::Sent {
                id: item.id,
                subject,
            });
        }
        Err(e) if e.permanent || now - item.created_at >= GIVE_UP_AFTER => {
            store.fail_outgoing(item.id, &e.message, None)?;
            emit(OutboxEvent::Failed {
                id: item.id,
                subject,
                error: e.message,
            });
        }
        Err(e) => {
            let retry_in = pause(item.attempts, MAX_RETRY_PAUSE);
            store.fail_outgoing(item.id, &e.message, Some(now + retry_in))?;
            emit(OutboxEvent::Retrying {
                id: item.id,
                subject,
                error: e.message,
                retry_in,
            });
        }
    }
    Ok(())
}

/// Notes the delivery. If that fails (a full disk, a locked database), the
/// message would be sent again at the next start, so it is worth insisting.
async fn delivered(store: &mut Store, id: i64, now: i64) -> Result<()> {
    let mut tries = 0;
    loop {
        match store.outgoing_delivered(id, now) {
            Ok(()) => return Ok(()),
            Err(e) if tries < 5 => {
                tries += 1;
                tracing::warn!(error = %e, "cannot note the delivery yet");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

async fn hand_over(
    account: &Account,
    credentials: &impl CredentialSource,
    item: &OutboxItem,
) -> std::result::Result<(), send::DeliveryError> {
    let fail = |message: &str, permanent| send::DeliveryError {
        message: message.to_string(),
        permanent,
    };
    let smtp = account.smtp.as_ref().ok_or_else(|| {
        fail(
            "Für dieses Konto ist kein Postausgangsserver eingerichtet.",
            true,
        )
    })?;
    let login = match credentials.smtp(account).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(fail(
                "Kein Passwort für den Postausgangsserver gespeichert. Bitte im Konto-Dialog das Passwort erneut eingeben.",
                true,
            ));
        }
        // An expired sign-in may come back; a missing one needs the user.
        Err(e) => return Err(fail(&e.to_string(), false)),
    };
    send::deliver(smtp, &login, &item.built).await
}

async fn file_copy(
    store: &mut Store,
    credentials: &impl CredentialSource,
    item: OutboxItem,
    now: i64,
    emit: &mut (impl FnMut(OutboxEvent) + Send),
) -> Result<()> {
    let account = account_of(store, &item)?;
    let folder = store
        .folders(item.account_id)?
        .into_iter()
        .find(|f| f.role == Some(FolderRole::Sent));
    let result = async {
        let account = account.ok_or_else(|| Error::Other("Konto nicht gefunden".into()))?;
        let folder = folder.ok_or_else(|| Error::Other("kein Gesendet-Ordner gefunden".into()))?;
        let login = credentials.imap(&account).await?;
        send::file_sent_copy(
            &account,
            &login,
            &folder.path,
            &item.built.message_id,
            &item.built.record,
        )
        .await
    }
    .await;
    match result {
        Ok(_) => {
            store.finish_outgoing(item.id)?;
            emit(OutboxEvent::Filed { id: item.id });
        }
        Err(e) => {
            let error = e.to_string();
            store.retry_copy_at(item.id, &error, now + pause(item.attempts, MAX_COPY_PAUSE))?;
            // Once is enough; the outbox shows it until it worked.
            if item.attempts == 1 {
                emit(OutboxEvent::SentCopyDelayed { id: item.id, error });
            }
        }
    }
    Ok(())
}
