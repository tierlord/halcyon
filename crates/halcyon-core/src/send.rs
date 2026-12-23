//! Sending mail: building the message, delivering it over SMTP and keeping a
//! copy in the sent folder.
//!
//! Messages are built once, when the user presses "Senden", and the exact
//! bytes go through the outbox (see [`crate::store::Store::queue_outgoing`]).
//! That makes "undo send" possible and guarantees that what lands in the
//! sent folder is what the recipients got.

use std::net::Ipv4Addr;
use std::time::{Duration, SystemTime};

use lettre::message::header::{ContentTransferEncoding, ContentType};
use lettre::message::{Attachment, Body, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials as SmtpCredentials, Mechanism};
use lettre::transport::smtp::extension::ClientId;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde::{Deserialize, Serialize};

use crate::draft_files::{DraftFile, OutgoingFile};
use crate::imap::{self, Credentials};
use crate::model::{Account, Security, ServerConfig};
use crate::reply::Recipient;
use crate::{Error, Result};

const SMTP_TIMEOUT: Duration = Duration::from_secs(30);

/// How long handing over a message may take in all: some servers check it for
/// minutes before they answer, and a slow line needs its time for the
/// attachments (10 KB/s). Without a limit, a connection that went silent
/// would hold up the outbox for good.
fn delivery_timeout(bytes: usize) -> Duration {
    Duration::from_secs(5 * 60 + bytes as u64 / 10_000)
}

/// What the composer hands over for sending.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Draft {
    pub account_id: i64,
    pub to: Vec<Recipient>,
    pub cc: Vec<Recipient>,
    pub bcc: Vec<Recipient>,
    pub subject: String,
    pub body: String,
    /// Message-ID (without `<>`) of the message this answers.
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// Local id of the message this answers, to mark it answered.
    pub reply_to_local_id: Option<i64>,
    /// Attached files; their contents are in the store
    /// ([`crate::store::Store::outgoing_files`]). Missing in drafts from
    /// before there were attachments.
    #[serde(default)]
    pub attachments: Vec<DraftFile>,
}

/// A built message, ready for the outbox.
#[derive(Clone, Debug)]
pub struct Built {
    /// The bytes sent to the server (without `Bcc`).
    pub wire: Vec<u8>,
    /// The copy for the sent folder (with `Bcc`, so the user can see it).
    pub record: Vec<u8>,
    pub envelope_from: String,
    pub envelope_to: Vec<String>,
    pub message_id: String,
}

fn mailbox(r: &Recipient) -> Result<Mailbox> {
    let address: Address = r
        .address
        .parse()
        .map_err(|_| Error::InvalidAddress(r.address.clone()))?;
    Ok(Mailbox::new(
        r.name.clone().filter(|n| !n.trim().is_empty()),
        address,
    ))
}

/// Builds the message; `files` are the contents of `draft.attachments`.
/// Fails on invalid addresses or without recipients.
pub fn build(
    draft: &Draft,
    files: &[OutgoingFile],
    account: &Account,
    date: SystemTime,
) -> Result<Built> {
    if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
        return Err(Error::Other("no recipients".into()));
    }
    build_unchecked(draft, files, account, date)
}

/// Builds the copy of an unfinished message for the drafts folder: no
/// recipients needed, `Bcc` kept, and a fresh `Message-ID` every time, so
/// the previous copy on the server can be told apart and removed.
///
/// Addresses the user has not finished typing are left out of the copy (they
/// stay in the local draft): a half address must not keep a draft off the
/// server.
pub fn build_draft(
    draft: &Draft,
    files: &[OutgoingFile],
    account: &Account,
    date: SystemTime,
) -> Result<(Vec<u8>, String)> {
    let complete = |list: &[Recipient]| -> Vec<Recipient> {
        list.iter()
            .filter(|r| mailbox(r).is_ok())
            .cloned()
            .collect()
    };
    let draft = Draft {
        to: complete(&draft.to),
        cc: complete(&draft.cc),
        bcc: complete(&draft.bcc),
        ..draft.clone()
    };
    let built = build_unchecked(&draft, files, account, date)?;
    Ok((built.record, built.message_id))
}

/// One attached file as a part of the message.
fn file_part(file: &OutgoingFile) -> Result<SinglePart> {
    let octets = "application/octet-stream";
    // Always base64, so every byte arrives as it is; the default would send
    // plain text as text, whose line ends change on the way. Attached mails
    // must not be encoded (RFC 2046), so they travel as plain files.
    let mime_type = match file.mime_type.to_ascii_lowercase() {
        m if m.starts_with("message/") || m.starts_with("multipart/") => octets,
        _ => &file.mime_type,
    };
    let content_type = ContentType::parse(mime_type)
        .or_else(|_| ContentType::parse(octets))
        .map_err(|e| Error::Other(e.to_string()))?;
    let body = Body::new_with_encoding(file.data.clone(), ContentTransferEncoding::Base64)
        .map_err(|_| Error::Other(format!("cannot encode {}", file.name)))?;
    Ok(Attachment::new(file.name.clone()).body(body, content_type))
}

fn build_unchecked(
    draft: &Draft,
    files: &[OutgoingFile],
    account: &Account,
    date: SystemTime,
) -> Result<Built> {
    if files.len() != draft.attachments.len() {
        return Err(Error::Other("attachments are missing".into()));
    }
    let from = mailbox(&Recipient {
        name: account.display_name.clone(),
        address: account.email.clone(),
    })?;
    let domain = account
        .email
        .rsplit_once('@')
        .map(|(_, d)| d.to_string())
        .unwrap_or_else(|| "halcyon.invalid".into());
    let message_id = format!("{}.{}@{}", unix_millis(date), random_token(), domain);

    let make = |keep_bcc: bool| -> Result<Message> {
        let mut b = Message::builder()
            .from(from.clone())
            .subject(draft.subject.clone())
            .date(date)
            .message_id(Some(format!("<{message_id}>")))
            .user_agent(concat!("Halcyon/", env!("CARGO_PKG_VERSION")).to_string());
        for r in &draft.to {
            b = b.to(mailbox(r)?);
        }
        for r in &draft.cc {
            b = b.cc(mailbox(r)?);
        }
        for r in &draft.bcc {
            b = b.bcc(mailbox(r)?);
        }
        if let Some(id) = &draft.in_reply_to {
            b = b.in_reply_to(format!("<{id}>"));
        }
        if !draft.references.is_empty() {
            let refs: Vec<String> = draft.references.iter().map(|r| format!("<{r}>")).collect();
            b = b.references(refs.join(" "));
        }
        if keep_bcc {
            b = b.keep_bcc();
        }
        if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
            // Only drafts get here. lettre insists on an envelope recipient;
            // the envelope is never part of the stored bytes.
            let placeholder: Address = "draft@halcyon.invalid"
                .parse()
                .map_err(|_| Error::Other("placeholder address".into()))?;
            let envelope =
                lettre::address::Envelope::new(Some(from.email.clone()), vec![placeholder])
                    .map_err(|e| Error::Other(e.to_string()))?;
            b = b.envelope(envelope);
        }
        // Normalise line endings; SMTP needs CRLF, which lettre produces.
        let text = draft.body.replace("\r\n", "\n");
        let message = if files.is_empty() {
            b.header(ContentType::TEXT_PLAIN).body(text)
        } else {
            let mut parts = MultiPart::mixed().singlepart(SinglePart::plain(text));
            for file in files {
                parts = parts.singlepart(file_part(file)?);
            }
            b.multipart(parts)
        };
        message.map_err(|e| Error::Other(e.to_string()))
    };

    let wire = make(false)?;
    let record = make(true)?;
    let envelope = wire.envelope();
    let mut bytes = wire.formatted();
    if draft.to.is_empty() && draft.cc.is_empty() {
        // Without any visible recipient some servers add an "Apparently-To"
        // that gives the hidden ones away, and spam filters count a missing
        // `To` against the mail. An empty group (RFC 5322, 3.4) avoids both.
        // Not in the copy, which shows the real recipients in `Bcc`.
        bytes.splice(0..0, *b"To: undisclosed-recipients:;\r\n");
    }
    Ok(Built {
        envelope_from: envelope.from().map(|a| a.to_string()).unwrap_or_default(),
        envelope_to: envelope.to().iter().map(|a| a.to_string()).collect(),
        wire: bytes,
        record: record.formatted(),
        message_id,
    })
}

fn unix_millis(t: SystemTime) -> u128 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    // Not secret, only unique: RandomState is seeded randomly per process.
    let mut h = RandomState::new().build_hasher();
    h.write_u128(unix_millis(SystemTime::now()));
    format!("{:016x}", h.finish())
}

fn transport(
    server: &ServerConfig,
    credentials: Option<&Credentials>,
) -> Result<AsyncSmtpTransport<Tokio1Executor>> {
    server.validate()?;
    let builder = match server.security {
        Security::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&server.host),
        Security::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&server.host),
        // Only for the local machine; `validate` rejects anything else.
        Security::Plain => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(
            &server.host,
        )),
    }
    .map_err(|e| Error::Tls(e.to_string()))?
    .port(server.port)
    // Otherwise lettre greets with this computer's name, which then stands in
    // the `Received` header every recipient can read.
    .hello_name(ClientId::Ipv4(Ipv4Addr::LOCALHOST))
    .timeout(Some(SMTP_TIMEOUT));
    let builder = match credentials {
        Some(Credentials::Password(pw)) => {
            builder.credentials(SmtpCredentials::new(server.username.clone(), pw.clone()))
        }
        // The access token takes the password's place; only XOAUTH2 may
        // carry it (PLAIN would send it as a password).
        Some(Credentials::OAuth2(token)) => builder
            .credentials(SmtpCredentials::new(server.username.clone(), token.clone()))
            .authentication(vec![Mechanism::Xoauth2]),
        None => builder,
    };
    Ok(builder.build())
}

/// Checks that the SMTP server is reachable and its TLS is valid, without
/// logging in.
pub async fn check_smtp(server: &ServerConfig) -> Result<()> {
    let ok = transport(server, None)?
        .test_connection()
        .await
        .map_err(|e| Error::Other(e.to_string()))?;
    if ok {
        Ok(())
    } else {
        Err(Error::Other(format!("{} antwortet nicht", server.host)))
    }
}

/// Why delivery failed, and whether trying again can help.
#[derive(Debug)]
pub struct DeliveryError {
    pub message: String,
    /// The server rejected the message for good (5xx): retrying is useless.
    pub permanent: bool,
}

/// Hands the message to the SMTP server.
pub async fn deliver(
    server: &ServerConfig,
    credentials: &Credentials,
    built: &Built,
) -> std::result::Result<(), DeliveryError> {
    let fail = |message: String, permanent| DeliveryError { message, permanent };
    let transport = transport(server, Some(credentials)).map_err(|e| fail(e.to_string(), true))?;
    let from: Address = built
        .envelope_from
        .parse()
        .map_err(|_| fail("invalid sender".into(), true))?;
    let to: Vec<Address> = built
        .envelope_to
        .iter()
        .filter_map(|a| a.parse().ok())
        .collect();
    let envelope =
        lettre::address::Envelope::new(Some(from), to).map_err(|e| fail(e.to_string(), true))?;
    let sending = transport.send_raw(&envelope, &built.wire);
    tokio::time::timeout(delivery_timeout(built.wire.len()), sending)
        .await
        .map_err(|_| fail("Der Postausgangsserver antwortet nicht mehr.".into(), false))?
        .map(|_| ())
        .map_err(|e| fail(e.to_string(), e.is_permanent()))
}

/// Puts the sent copy into the sent folder. Gmail files sent mail itself, so
/// it is skipped there (it would appear twice).
pub async fn file_sent_copy(
    account: &Account,
    imap_credentials: &Credentials,
    sent_folder: &str,
    message_id: &str,
    record: &[u8],
) -> Result<bool> {
    let (mut session, caps) = imap::login(&account.imap, imap_credentials).await?;
    if caps.gmail {
        let _ = session.logout().await;
        return Ok(false);
    }
    // An earlier attempt may have got through although its answer did not, and
    // some providers file sent mail themselves.
    session.examine(sent_folder).await?;
    let there = imap::search(
        &mut session,
        &format!("HEADER Message-ID \"<{message_id}>\""),
    )
    .await?;
    if !there.is_empty() {
        let _ = session.logout().await;
        return Ok(false);
    }
    session
        .append(sent_folder, Some("(\\Seen)"), None, record)
        .await?;
    let _ = session.logout().await;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuthMethod, ServerConfig};

    fn account() -> Account {
        Account {
            id: 1,
            email: "max@mail.example".into(),
            display_name: Some("Max Muster".into()),
            imap: ServerConfig {
                host: "imap.mail.example".into(),
                port: 993,
                security: Security::Tls,
                username: "max@mail.example".into(),
                auth: AuthMethod::Password,
            },
            smtp: None,
        }
    }

    fn rcpt(name: Option<&str>, address: &str) -> Recipient {
        Recipient {
            name: name.map(str::to_string),
            address: address.into(),
        }
    }

    #[test]
    fn hidden_recipients_leave_a_neutral_to() {
        let draft = Draft {
            account_id: 1,
            bcc: vec![rcpt(None, "geheim@example.org")],
            subject: "Einladung".into(),
            body: "Hallo".into(),
            ..Draft::default()
        };
        let built = build(&draft, &[], &account(), SystemTime::UNIX_EPOCH).unwrap();
        let wire = String::from_utf8(built.wire).unwrap();
        assert!(wire.starts_with("To: undisclosed-recipients:;\r\n"));
        assert!(!wire.contains("geheim@example.org"));
        assert_eq!(built.envelope_to, ["geheim@example.org"]);
        let record = String::from_utf8(built.record).unwrap();
        assert!(record.contains("Bcc: geheim@example.org"));
        assert!(!record.contains("undisclosed"));
    }

    #[test]
    fn builds_a_draft_without_recipients() {
        let draft = Draft {
            account_id: 1,
            subject: "Halb fertig".into(),
            body: "Erster Gedanke".into(),
            ..Draft::default()
        };
        let (bytes, id) = build_draft(&draft, &[], &account(), SystemTime::UNIX_EPOCH).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Subject: Halb fertig"));
        assert!(text.contains(&format!("Message-ID: <{id}>")));
        assert!(!text.contains("halcyon.invalid"));
        assert!(build(&draft, &[], &account(), SystemTime::UNIX_EPOCH).is_err());
    }

    #[test]
    fn half_typed_addresses_do_not_block_the_draft_copy() {
        let draft = Draft {
            account_id: 1,
            to: vec![rcpt(None, "anna@example.org"), rcpt(None, "bern")],
            ..Draft::default()
        };
        let (bytes, _) = build_draft(&draft, &[], &account(), SystemTime::UNIX_EPOCH).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("anna@example.org"));
        assert!(!text.contains("bern"));
    }

    #[test]
    fn every_draft_copy_gets_its_own_message_id() {
        let draft = Draft {
            account_id: 1,
            to: vec![rcpt(None, "anna@example.org")],
            bcc: vec![rcpt(None, "chef@example.org")],
            ..Draft::default()
        };
        let (bytes, a) = build_draft(&draft, &[], &account(), SystemTime::UNIX_EPOCH).unwrap();
        let (_, b) = build_draft(&draft, &[], &account(), SystemTime::UNIX_EPOCH).unwrap();
        assert_ne!(a, b);
        assert!(String::from_utf8_lossy(&bytes).contains("chef@example.org"));
    }

    #[test]
    fn builds_a_reply_with_threading_and_hidden_bcc() {
        let draft = Draft {
            account_id: 1,
            to: vec![rcpt(Some("Kranz, Sabine"), "kranz@zulieferer.example")],
            cc: vec![rcpt(None, "jonas@werkstatt.example")],
            bcc: vec![rcpt(None, "archiv@mail.example")],
            subject: "Re: Angebot – Rückfrage".into(),
            body: "Hallo Sabine,\r\npasst.\n\n> alt".into(),
            in_reply_to: Some("m1@zulieferer.example".into()),
            references: vec![
                "r0@zulieferer.example".into(),
                "m1@zulieferer.example".into(),
            ],
            reply_to_local_id: Some(7),
            attachments: Vec::new(),
        };
        let built = build(
            &draft,
            &[],
            &account(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_294_900),
        )
        .unwrap();
        let wire = String::from_utf8_lossy(&built.wire);
        let record = String::from_utf8_lossy(&built.record);

        assert!(
            wire.contains("In-Reply-To: <m1@zulieferer.example>"),
            "{wire}"
        );
        assert!(wire.contains("References: <r0@zulieferer.example> <m1@zulieferer.example>"));
        assert!(
            wire.contains("From: \"Max Muster\" <max@mail.example>")
                || wire.contains("From: Max Muster <max@mail.example>"),
            "{wire}"
        );
        assert!(wire.contains(&format!("Message-ID: <{}>", built.message_id)));
        // Bcc never reaches the recipients, but the sent copy keeps it.
        assert!(!wire.contains("archiv@mail.example"));
        assert!(record.contains("archiv@mail.example"));
        assert!(
            built
                .envelope_to
                .contains(&"archiv@mail.example".to_string())
        );
        assert_eq!(built.envelope_to.len(), 3);
        // Same message: identical Message-ID in both copies.
        assert!(record.contains(&format!("<{}>", built.message_id)));
    }

    #[test]
    fn refuses_bad_drafts() {
        let mut draft = Draft {
            subject: "x".into(),
            ..Default::default()
        };
        assert!(build(&draft, &[], &account(), SystemTime::now()).is_err());
        draft.to = vec![rcpt(None, "kein-at-zeichen")];
        assert!(build(&draft, &[], &account(), SystemTime::now()).is_err());
    }

    #[test]
    fn attachments_arrive_byte_for_byte() {
        let file = |name: &str, mime_type: &str, data: &[u8]| OutgoingFile {
            name: name.into(),
            mime_type: mime_type.into(),
            data: data.to_vec(),
        };
        let all_bytes: Vec<u8> = (0..=255).cycle().take(10_000).collect();
        let files = [
            file("Übersicht für März.pdf", "application/pdf", &all_bytes),
            // Line ends of text files stay as they are.
            file("notiz.txt", "text/plain", b"a\nb\r\nc\n"),
            file("alt.eml", "message/rfc822", b"Subject: alt\n\nText\n"),
            file("leer", "kein typ", b""),
        ];
        let refer = |f: &OutgoingFile| DraftFile {
            id: 0,
            name: f.name.clone(),
            mime_type: f.mime_type.clone(),
            size: f.data.len(),
        };
        let draft = Draft {
            account_id: 1,
            to: vec![rcpt(None, "anna@example.org")],
            body: "Grüße\n\nanbei alles".into(),
            attachments: files.iter().map(refer).collect(),
            ..Draft::default()
        };
        let built = build(&draft, &files, &account(), SystemTime::now()).unwrap();
        for raw in [&built.wire, &built.record] {
            let got = crate::content::parse(raw);
            assert_eq!(
                got.text.unwrap().replace("\r\n", "\n").trim_end(),
                draft.body
            );
            let names: Vec<_> = got.attachments.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(
                names,
                ["Übersicht für März.pdf", "notiz.txt", "alt.eml", "leer"]
            );
            for (a, f) in got.attachments.iter().zip(&files) {
                let data = crate::content::attachment_data(raw, a.part).unwrap();
                assert_eq!(data, f.data, "{}", f.name);
            }
            // SMTP allows 998 characters per line.
            assert!(raw.split(|b| *b == b'\n').all(|l| l.len() <= 998));
        }
        // Never silently without the files.
        assert!(build(&draft, &[], &account(), SystemTime::now()).is_err());
    }
}
