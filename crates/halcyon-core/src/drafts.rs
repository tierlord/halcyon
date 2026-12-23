//! Drafts: unfinished messages that survive closing the editor, a crash and
//! a switch to another device.
//!
//! The editor saves its state locally every few seconds ([`Store::save_draft`]);
//! that is cheap and never touches the network. When the user leaves a draft
//! (closes the editor, starts another message), it is marked for upload, and
//! a background run copies it into the account's drafts folder
//! ([`upload`]). Each upload is a new message with a fresh `Message-ID`; the
//! previous copy is removed afterwards, so the server never holds two
//! versions for long and never none.
//!
//! Copies that are no longer wanted (the draft was sent or thrown away) are
//! remembered in `draft_removals` until the server confirms they are gone.

use std::time::SystemTime;

use futures::TryStreamExt;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::content;
use crate::imap::{self, Credentials};
use crate::model::{Account, FolderRole};
use crate::reply::{Recipient, parse_recipient};
use crate::send::{self, Draft};
use crate::store::Store;
use crate::{Error, Result};

/// A draft as the editor and the list of drafts see it.
#[derive(Clone, Debug, Serialize)]
pub struct StoredDraft {
    pub id: i64,
    pub draft: Draft,
    pub updated_at: i64,
}

/// A draft waiting to be copied to the server.
#[derive(Clone, Debug)]
pub struct PendingUpload {
    pub id: i64,
    pub account_id: i64,
    pub draft: Draft,
    /// Version stamp: the upload only counts if the draft did not change
    /// meanwhile.
    pub updated_at: i64,
    pub server_message_id: Option<String>,
}

/// Values of `drafts.upload_pending` besides 0 (the server copy is current).
const UPLOAD: i64 = 1;
/// Changed in an open editor; uploaded once the draft is left.
const IN_EDITOR: i64 = 2;

fn decode(raw: &str) -> Result<Draft> {
    serde_json::from_str(raw).map_err(|e| Error::Other(e.to_string()))
}

fn encode(draft: &Draft) -> Result<String> {
    serde_json::to_string(draft).map_err(|e| Error::Other(e.to_string()))
}

impl Store {
    /// Saves the editor's state. Without `id` a new draft is created. With
    /// `upload`, the server copy is brought up to date in the background;
    /// without, that waits until the draft is left, or until the next start
    /// if Halcyon ends first ([`Store::queue_interrupted_drafts`]).
    /// Returns the draft's id.
    pub fn save_draft(
        &self,
        id: Option<i64>,
        draft: &Draft,
        upload: bool,
        now: i64,
    ) -> Result<i64> {
        let data = encode(draft)?;
        let pending = if upload { UPLOAD } else { IN_EDITOR };
        if let Some(id) = id {
            let previous: Option<(i64, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT account_id, server_message_id FROM drafts WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((account_id, server_id)) = previous {
                // Moved to another account: the old account's copy goes.
                let moved = account_id != draft.account_id;
                if moved && let Some(old) = &server_id {
                    self.queue_draft_removal(account_id, old)?;
                }
                self.conn.execute(
                    "UPDATE drafts SET account_id = ?2, draft = ?3, updated_at = ?4,
                        upload_pending = CASE WHEN upload_pending = 1 THEN 1 ELSE ?5 END,
                        server_message_id = CASE WHEN ?6 THEN NULL ELSE server_message_id END
                     WHERE id = ?1",
                    params![id, draft.account_id, data, now, pending, moved],
                )?;
                return Ok(id);
            }
        }
        self.conn.execute(
            "INSERT INTO drafts (account_id, draft, updated_at, upload_pending)
             VALUES (?1, ?2, ?3, ?4)",
            params![draft.account_id, data, now, pending],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Marks drafts for upload whose editor was still open when Halcyon
    /// ended (quit or crash). The list only shows the drafts folder, so
    /// without this their text would be saved but out of reach. Call at the
    /// start, before any editor is open.
    pub fn queue_interrupted_drafts(&self) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE drafts SET upload_pending = ?1 WHERE upload_pending = ?2",
            params![UPLOAD, IN_EDITOR],
        )?)
    }

    pub fn draft(&self, id: i64) -> Result<Option<StoredDraft>> {
        self.conn
            .query_row(
                "SELECT id, draft, updated_at FROM drafts WHERE id = ?1",
                [id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get(2)?)),
            )
            .optional()?
            .map(|(id, raw, updated_at)| {
                Ok(StoredDraft {
                    id,
                    draft: decode(&raw)?,
                    updated_at,
                })
            })
            .transpose()
    }

    /// All drafts, newest first.
    pub fn drafts(&self) -> Result<Vec<StoredDraft>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, draft, updated_at FROM drafts ORDER BY updated_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, raw, updated_at)| {
                Ok(StoredDraft {
                    id,
                    draft: decode(&raw)?,
                    updated_at,
                })
            })
            .collect()
    }

    /// Removes a draft (sent or thrown away), including its server copy.
    pub fn discard_draft(&self, id: i64) -> Result<()> {
        let row: Option<(i64, Option<String>)> = self
            .conn
            .query_row(
                "DELETE FROM drafts WHERE id = ?1 RETURNING account_id, server_message_id",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((account_id, Some(server_id))) = row {
            self.queue_draft_removal(account_id, &server_id)?;
        }
        Ok(())
    }

    /// Starts editing a draft that is on the server (saved here earlier, or
    /// written in another program). The local draft takes over the server
    /// copy, so the next upload replaces it. Returns the local draft.
    ///
    /// Drafts with attachments are refused: Halcyon cannot send attachments
    /// yet, and replacing the server copy would delete them.
    pub fn adopt_server_draft(&self, message_id: i64, raw: &[u8], now: i64) -> Result<StoredDraft> {
        let message = self
            .message(message_id)?
            .ok_or_else(|| Error::Other("message not found".into()))?;
        if let Some(rfc_id) = &message.header.message_id {
            let existing: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM drafts WHERE account_id = ?1 AND server_message_id = ?2",
                    params![message.account_id, rfc_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = existing {
                return self
                    .draft(id)?
                    .ok_or_else(|| Error::Other("draft vanished".into()));
            }
        }
        let content = content::parse(raw);
        if !content.attachments.is_empty() {
            return Err(Error::Other(
                "Dieser Entwurf hat Anhänge oder Bilder. Halcyon kann sie noch nicht übernehmen; \
                 bitte bearbeite ihn in dem Programm, in dem du ihn begonnen hast."
                    .into(),
            ));
        }
        let recipients = |list: &[String]| -> Vec<Recipient> {
            list.iter().filter_map(|s| parse_recipient(s)).collect()
        };
        let header = &message.header;
        let draft = Draft {
            account_id: message.account_id,
            to: recipients(&header.to),
            cc: recipients(&header.cc),
            bcc: recipients(&imap::bcc_addresses(raw)),
            subject: header.subject.clone().unwrap_or_default(),
            body: content.text.unwrap_or_default(),
            in_reply_to: header.in_reply_to.clone(),
            references: header.references.clone(),
            reply_to_local_id: None,
        };
        self.conn.execute(
            "INSERT INTO drafts (account_id, draft, updated_at, upload_pending, server_message_id)
             VALUES (?1, ?2, ?3, 0, ?4)",
            params![message.account_id, encode(&draft)?, now, header.message_id],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(StoredDraft {
            id,
            draft,
            updated_at: now,
        })
    }

    pub fn pending_draft_uploads(&self) -> Result<Vec<PendingUpload>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, draft, updated_at, server_message_id
             FROM drafts WHERE upload_pending = 1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, account_id, raw, updated_at, server_message_id)| {
                Ok(PendingUpload {
                    id,
                    account_id,
                    draft: decode(&raw)?,
                    updated_at,
                    server_message_id,
                })
            })
            .collect()
    }

    /// Records a finished upload. The replaced copy is queued for removal.
    /// If the draft changed meanwhile it stays marked; if it was thrown
    /// away meanwhile, the new copy is removed too.
    pub fn finish_draft_upload(&self, upload: &PendingUpload, new_message_id: &str) -> Result<()> {
        if let Some(old) = &upload.server_message_id {
            self.queue_draft_removal(upload.account_id, old)?;
        }
        let updated = self.conn.execute(
            "UPDATE drafts SET server_message_id = ?2,
                upload_pending = CASE WHEN updated_at = ?3 THEN 0 ELSE upload_pending END
             WHERE id = ?1 AND account_id = ?4",
            params![
                upload.id,
                new_message_id,
                upload.updated_at,
                upload.account_id
            ],
        )?;
        if updated == 0 {
            self.queue_draft_removal(upload.account_id, new_message_id)?;
        }
        Ok(())
    }

    fn queue_draft_removal(&self, account_id: i64, message_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO draft_removals (account_id, message_id) VALUES (?1, ?2)",
            params![account_id, message_id],
        )?;
        Ok(())
    }

    /// Server copies to remove, per account.
    pub fn pending_draft_removals(&self) -> Result<Vec<(i64, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT account_id, message_id FROM draft_removals ORDER BY account_id")?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn finish_draft_removal(&self, account_id: i64, message_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM draft_removals WHERE account_id = ?1 AND message_id = ?2",
            params![account_id, message_id],
        )?;
        Ok(())
    }

    /// Path of the account's drafts folder, if the server has one.
    pub fn drafts_folder(&self, account_id: i64) -> Result<Option<String>> {
        Ok(self
            .folders(account_id)?
            .into_iter()
            .find(|f| f.role == Some(FolderRole::Drafts))
            .map(|f| f.path))
    }
}

/// Copies a draft into the drafts folder. Returns the new copy's
/// `Message-ID`. The previous copy is not touched here; see
/// [`remove_from_server`].
pub async fn upload(
    account: &Account,
    credentials: &Credentials,
    folder: &str,
    draft: &Draft,
) -> Result<String> {
    let (bytes, message_id) = send::build_draft(draft, account, SystemTime::now())?;
    let (mut session, _caps) = imap::login(&account.imap, credentials).await?;
    let appended = session
        .append(folder, Some("(\\Draft \\Seen)"), None, &bytes)
        .await;
    let _ = session.logout().await;
    appended?;
    Ok(message_id)
}

/// Removes copies from the drafts folder by `Message-ID`. Returns the ids
/// that are gone now (including ones that were already gone).
pub async fn remove_from_server(
    account: &Account,
    credentials: &Credentials,
    folder: &str,
    message_ids: &[String],
) -> Result<Vec<String>> {
    let (mut session, caps) = imap::login(&account.imap, credentials).await?;
    session.select(folder).await?;
    let mut done = Vec::new();
    for id in message_ids {
        // Message-IDs come from Halcyon or the server, never from mail
        // content, but quotes would still break the command.
        if id.contains('"') || id.contains('\\') {
            done.push(id.clone());
            continue;
        }
        let uids = session
            .uid_search(format!("HEADER Message-ID \"<{id}>\""))
            .await?;
        if !uids.is_empty() {
            let set = crate::sync::uid_set(&uids.into_iter().collect::<Vec<_>>());
            let _: Vec<_> = session
                .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                .await?
                .try_collect()
                .await?;
            if caps.uidplus {
                let _: Vec<_> = session.uid_expunge(&set).await?.try_collect().await?;
            } else {
                let _: Vec<_> = session.expunge().await?.try_collect().await?;
            }
        }
        done.push(id.clone());
    }
    let _ = session.logout().await;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuthMethod, Security, ServerConfig};

    fn store() -> (Store, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for email in ["max@example.org", "max@example.net"] {
            let a = store
                .add_account(&Account {
                    id: 0,
                    email: email.into(),
                    display_name: None,
                    imap: ServerConfig {
                        host: "imap.example.org".into(),
                        port: 993,
                        security: Security::Tls,
                        username: email.into(),
                        auth: AuthMethod::Password,
                    },
                    smtp: None,
                })
                .unwrap();
            ids.push(a.id);
        }
        (store, ids[0], ids[1])
    }

    fn draft(account_id: i64, body: &str) -> Draft {
        Draft {
            account_id,
            subject: "Angebot".into(),
            body: body.into(),
            ..Draft::default()
        }
    }

    #[test]
    fn autosave_stays_local_until_the_draft_is_left() {
        let (s, a, _) = store();
        let id = s.save_draft(None, &draft(a, "Hallo"), false, 10).unwrap();
        assert_eq!(
            s.save_draft(Some(id), &draft(a, "Hallo Anna"), false, 11)
                .unwrap(),
            id
        );
        assert!(s.pending_draft_uploads().unwrap().is_empty());
        assert_eq!(s.drafts().unwrap()[0].draft.body, "Hallo Anna");

        s.save_draft(Some(id), &draft(a, "Hallo Anna"), true, 12)
            .unwrap();
        let pending = s.pending_draft_uploads().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].updated_at, 12);
    }

    #[test]
    fn a_draft_open_when_halcyon_ended_is_uploaded_at_the_next_start() {
        let (s, a, _) = store();
        s.save_draft(None, &draft(a, "mitten im Satz"), false, 10)
            .unwrap();
        assert!(s.pending_draft_uploads().unwrap().is_empty());

        assert_eq!(s.queue_interrupted_drafts().unwrap(), 1);
        let upload = s.pending_draft_uploads().unwrap().remove(0);
        assert_eq!(upload.draft.body, "mitten im Satz");
        // Once it is on the server, the next start leaves it alone.
        s.finish_draft_upload(&upload, "1@example.org").unwrap();
        assert_eq!(s.queue_interrupted_drafts().unwrap(), 0);
        assert!(s.pending_draft_uploads().unwrap().is_empty());
    }

    /// A mail in the drafts folder, written in another program.
    fn server_draft(s: &mut Store, account_id: i64) -> i64 {
        let folder = s
            .upsert_folder(account_id, "Drafts", None, Some(FolderRole::Drafts), true)
            .unwrap();
        let header = crate::model::MessageHeader {
            uid: 1,
            message_id: Some("fremd@example.org".into()),
            subject: Some("Angebot".into()),
            to: vec!["Anna <anna@example.org>".into()],
            ..Default::default()
        };
        s.insert_messages(folder.id, &[header]).unwrap();
        s.recent_messages(None, 1).unwrap()[0].id
    }

    #[test]
    fn a_server_draft_keeps_its_hidden_recipients() {
        let (mut s, a, _) = store();
        let id = server_draft(&mut s, a);
        let raw = b"To: Anna <anna@example.org>\r\nBcc: Chef <chef@example.org>\r\n\
            Subject: Angebot\r\n\r\nHallo Anna\r\n";
        let d = s.adopt_server_draft(id, raw, 10).unwrap();
        assert_eq!(d.draft.to[0].address, "anna@example.org");
        assert_eq!(d.draft.bcc[0].address, "chef@example.org");
        assert_eq!(d.draft.body.trim(), "Hallo Anna");
        // Opened a second time: the same local draft.
        assert_eq!(s.adopt_server_draft(id, raw, 11).unwrap().id, d.id);
    }

    #[test]
    fn a_server_draft_with_attachments_is_left_alone() {
        let (mut s, a, _) = store();
        let id = server_draft(&mut s, a);
        let raw = b"Subject: Angebot\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=b\r\n\r\n\
            --b\r\nContent-Type: text/plain\r\n\r\nHallo\r\n\
            --b\r\nContent-Type: application/pdf; name=a.pdf\r\n\
            Content-Disposition: attachment; filename=a.pdf\r\n\r\nPDF\r\n--b--\r\n";
        assert!(s.adopt_server_draft(id, raw, 10).is_err());
        assert!(s.drafts().unwrap().is_empty());
    }

    #[test]
    fn an_upload_replaces_the_previous_server_copy() {
        let (s, a, _) = store();
        let id = s.save_draft(None, &draft(a, "eins"), true, 10).unwrap();
        let first = s.pending_draft_uploads().unwrap().remove(0);
        s.finish_draft_upload(&first, "1@example.org").unwrap();
        assert!(s.pending_draft_uploads().unwrap().is_empty());
        assert!(s.pending_draft_removals().unwrap().is_empty());

        s.save_draft(Some(id), &draft(a, "zwei"), true, 20).unwrap();
        let second = s.pending_draft_uploads().unwrap().remove(0);
        assert_eq!(second.server_message_id.as_deref(), Some("1@example.org"));
        s.finish_draft_upload(&second, "2@example.org").unwrap();
        assert_eq!(
            s.pending_draft_removals().unwrap(),
            vec![(a, "1@example.org".to_string())]
        );
    }

    #[test]
    fn an_edit_during_the_upload_keeps_the_draft_pending() {
        let (s, a, _) = store();
        let id = s.save_draft(None, &draft(a, "eins"), true, 10).unwrap();
        let upload = s.pending_draft_uploads().unwrap().remove(0);
        s.save_draft(Some(id), &draft(a, "eins und mehr"), false, 11)
            .unwrap();
        s.finish_draft_upload(&upload, "1@example.org").unwrap();
        let again = s.pending_draft_uploads().unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].server_message_id.as_deref(), Some("1@example.org"));
    }

    #[test]
    fn discarding_removes_the_server_copy_too() {
        let (s, a, _) = store();
        let id = s.save_draft(None, &draft(a, "eins"), true, 10).unwrap();
        let upload = s.pending_draft_uploads().unwrap().remove(0);
        s.finish_draft_upload(&upload, "1@example.org").unwrap();
        s.discard_draft(id).unwrap();
        assert!(s.drafts().unwrap().is_empty());
        assert_eq!(
            s.pending_draft_removals().unwrap(),
            vec![(a, "1@example.org".to_string())]
        );
        s.finish_draft_removal(a, "1@example.org").unwrap();
        assert!(s.pending_draft_removals().unwrap().is_empty());
    }

    #[test]
    fn a_draft_thrown_away_during_its_upload_leaves_nothing_behind() {
        let (s, a, _) = store();
        let id = s.save_draft(None, &draft(a, "eins"), true, 10).unwrap();
        let upload = s.pending_draft_uploads().unwrap().remove(0);
        s.discard_draft(id).unwrap();
        s.finish_draft_upload(&upload, "1@example.org").unwrap();
        assert_eq!(
            s.pending_draft_removals().unwrap(),
            vec![(a, "1@example.org".to_string())]
        );
    }

    #[test]
    fn switching_the_account_moves_the_server_copy() {
        let (s, a, b) = store();
        let id = s.save_draft(None, &draft(a, "eins"), true, 10).unwrap();
        let upload = s.pending_draft_uploads().unwrap().remove(0);
        s.finish_draft_upload(&upload, "1@example.org").unwrap();
        s.save_draft(Some(id), &draft(b, "eins"), true, 11).unwrap();
        assert_eq!(
            s.pending_draft_removals().unwrap(),
            vec![(a, "1@example.org".to_string())]
        );
        let pending = s.pending_draft_uploads().unwrap();
        assert_eq!(pending[0].account_id, b);
        assert_eq!(pending[0].server_message_id, None);
    }
}
