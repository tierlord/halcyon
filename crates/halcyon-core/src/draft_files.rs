//! Files attached to a message that is being written.
//!
//! A file is copied into the (encrypted) database the moment it is attached,
//! so the mail does not depend on it any more: it may be moved, changed or
//! deleted, and the draft still has what the user chose. Drafts and the
//! outbox only refer to the copies ([`DraftFile`]); copies that nothing refers
//! to are cleaned up later ([`Store::drop_unused_draft_files`]), because an
//! open editor may hold files it has not saved yet.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::content;
use crate::store::Store;
use crate::{Error, Result};

/// All files of one message together. Far above what mail servers take
/// (usually 20 to 50 MB); it only keeps a slip (a film, a disk image) from
/// filling memory and database.
pub const MAX_TOTAL: usize = 100 * 1024 * 1024;

/// Embedded images below this are taken for logos and signature decoration
/// and stay behind when a mail is forwarded as plain text.
const MIN_EMBEDDED_IMAGE: usize = 30 * 1024;

/// Signatures of the original text. They are void once it is forwarded.
const SIGNATURES: &[&str] = &[
    "application/pgp-signature",
    "application/pkcs7-signature",
    "application/x-pkcs7-signature",
];

/// A stored file as drafts refer to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftFile {
    pub id: i64,
    pub name: String,
    pub mime_type: String,
    pub size: usize,
}

/// A file with its content, ready to go into a message.
#[derive(Clone, Debug)]
pub struct OutgoingFile {
    pub name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

impl Store {
    pub fn add_draft_file(
        &self,
        name: &str,
        mime_type: &str,
        data: &[u8],
        now: i64,
    ) -> Result<DraftFile> {
        if data.len() > MAX_TOTAL {
            return Err(too_large());
        }
        let name = content::safe_file_name(name);
        let mime_type = match mime_type.trim() {
            "" => "application/octet-stream",
            m => m,
        };
        self.conn.execute(
            "INSERT INTO draft_files (name, mime_type, data, added_at) VALUES (?1, ?2, ?3, ?4)",
            params![name, mime_type, data, now],
        )?;
        Ok(DraftFile {
            id: self.conn.last_insert_rowid(),
            name,
            mime_type: mime_type.to_string(),
            size: data.len(),
        })
    }

    /// The contents, in the same order. Fails if one is missing: a mail must
    /// not leave without a file its text may speak of.
    pub fn outgoing_files(&self, files: &[DraftFile]) -> Result<Vec<OutgoingFile>> {
        if files.iter().map(|f| f.size).sum::<usize>() > MAX_TOTAL {
            return Err(too_large());
        }
        files
            .iter()
            .map(|f| {
                let data = self
                    .conn
                    .query_row("SELECT data FROM draft_files WHERE id = ?1", [f.id], |r| {
                        r.get(0)
                    })
                    .optional()?
                    .ok_or_else(|| {
                        Error::Other(format!(
                            "Der Anhang „{}“ fehlt. Bitte entferne ihn und füge ihn neu hinzu.",
                            f.name
                        ))
                    })?;
                Ok(OutgoingFile {
                    name: f.name.clone(),
                    mime_type: f.mime_type.clone(),
                    data,
                })
            })
            .collect()
    }

    /// Copies the files of a received message for forwarding it. The text goes
    /// along as plain text, so pictures embedded in it become files too.
    pub fn files_to_forward(&self, raw: &[u8], now: i64) -> Result<Vec<DraftFile>> {
        self.copy_files(raw, now, |a| {
            !SIGNATURES.contains(&a.mime_type.as_str())
                && (!a.inline || a.size >= MIN_EMBEDDED_IMAGE)
        })
    }

    /// Copies all files of a draft that was begun elsewhere.
    pub(crate) fn files_of_draft(&self, raw: &[u8], now: i64) -> Result<Vec<DraftFile>> {
        self.copy_files(raw, now, |_| true)
    }

    fn copy_files(
        &self,
        raw: &[u8],
        now: i64,
        wanted: impl Fn(&content::Attachment) -> bool,
    ) -> Result<Vec<DraftFile>> {
        content::parse(raw)
            .attachments
            .iter()
            .filter(|a| wanted(a))
            .map(|a| {
                let data = content::attachment_data(raw, a.part)
                    .filter(|d| !d.is_empty() || a.size == 0)
                    .ok_or_else(|| {
                        Error::Other(format!("Der Anhang „{}“ ist nicht lesbar.", a.name))
                    })?;
                self.add_draft_file(&a.name, &a.mime_type, &data, now)
            })
            .collect()
    }

    /// Removes files added before `before` that neither a draft nor the outbox
    /// refers to.
    pub fn drop_unused_draft_files(&self, before: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM draft_files WHERE added_at < ?1 AND id NOT IN (
                SELECT f.value ->> '$.id' FROM drafts, json_each(drafts.draft, '$.attachments') f
                WHERE f.value ->> '$.id' IS NOT NULL
                UNION
                SELECT f.value ->> '$.id' FROM outbox, json_each(outbox.draft, '$.attachments') f
                WHERE f.value ->> '$.id' IS NOT NULL
             )",
            [before],
        )?)
    }
}

fn too_large() -> Error {
    Error::Other(format!(
        "Zusammen dürfen Anhänge höchstens {} MB groß sein.",
        MAX_TOTAL / 1024 / 1024
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send::{self, Draft};
    use crate::store::tests::account;

    fn draft_with(account_id: i64, files: Vec<DraftFile>) -> Draft {
        Draft {
            account_id,
            to: vec![crate::reply::Recipient {
                name: None,
                address: "anna@example.org".into(),
            }],
            attachments: files,
            ..Draft::default()
        }
    }

    #[test]
    fn files_stay_as_long_as_something_refers_to_them() {
        let s = Store::open_in_memory().unwrap();
        let a = s.add_account(&account("max@example.org")).unwrap();
        let add = |name: &str| s.add_draft_file(name, "", name.as_bytes(), 10).unwrap();
        let (in_draft, in_outbox, unused) = (add("a.txt"), add("b.txt"), add("c.txt"));
        s.save_draft(None, &draft_with(a.id, vec![in_draft.clone()]), false, 10)
            .unwrap();
        // One without files, as older versions wrote it.
        s.save_draft(None, &draft_with(a.id, vec![]), false, 10)
            .unwrap();
        let mail = draft_with(a.id, vec![in_outbox.clone()]);
        let files = s.outgoing_files(&mail.attachments).unwrap();
        let built = send::build(&mail, &files, &a, std::time::SystemTime::now()).unwrap();
        s.queue_outgoing(&mail, &built, 10).unwrap();

        assert_eq!(s.drop_unused_draft_files(10).unwrap(), 0, "too fresh");
        assert_eq!(s.drop_unused_draft_files(11).unwrap(), 1);
        assert_eq!(
            s.outgoing_files(&[in_draft, in_outbox]).unwrap()[1].data,
            b"b.txt"
        );
        assert!(s.outgoing_files(&[unused]).is_err());
    }

    #[test]
    fn forwarding_takes_files_and_pictures_but_no_logos() {
        let s = Store::open_in_memory().unwrap();
        let picture = |cid: &str, len: usize| {
            use base64::Engine;
            let data = base64::engine::general_purpose::STANDARD.encode(vec![7u8; len]);
            format!(
                "--r\r\nContent-Type: image/png; name={cid}.png\r\nContent-ID: <{cid}>\r\n\
                 Content-Transfer-Encoding: base64\r\nContent-Disposition: inline\r\n\r\n{data}\r\n"
            )
        };
        let raw = format!(
            "Subject: x\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=b\r\n\r\n\
             --b\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
             --r\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo\"><img src=\"cid:foto\">\r\n\
             {}{}--r--\r\n\
             --b\r\nContent-Type: application/pdf\r\n\
             Content-Disposition: attachment; filename=a.pdf\r\n\r\nPDF\r\n\
             --b\r\nContent-Type: message/rfc822\r\n\
             Content-Disposition: attachment; filename=b.eml\r\n\r\nSubject: alt\r\n\r\nText\r\n\
             --b\r\nContent-Type: application/pgp-signature; name=s.asc\r\n\
             Content-Disposition: attachment; filename=s.asc\r\n\r\nSIG\r\n--b--\r\n",
            picture("logo", 500),
            picture("foto", 40_000),
        );
        let files = s.files_to_forward(raw.as_bytes(), 1).unwrap();
        let names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["foto.png", "a.pdf", "b.eml"]);
        let data = s.outgoing_files(&files).unwrap();
        assert_eq!(data[0].data.len(), 40_000);
        assert_eq!(data[1].data.trim_ascii(), b"PDF");
        assert!(data[2].data.starts_with(b"Subject: alt"));
    }

    #[test]
    fn a_film_is_refused() {
        let s = Store::open_in_memory().unwrap();
        let big = DraftFile {
            id: 1,
            name: "a".into(),
            mime_type: "video/mp4".into(),
            size: MAX_TOTAL,
        };
        let small = DraftFile {
            size: 1,
            ..big.clone()
        };
        let e = s.outgoing_files(&[big, small]).unwrap_err();
        assert!(e.to_string().contains("100 MB"));
    }
}
