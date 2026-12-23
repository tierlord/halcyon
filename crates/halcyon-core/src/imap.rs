//! IMAP connections: TLS / STARTTLS setup, login and header parsing.

use std::collections::HashSet;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use async_imap::error::Error as ImapError;
use async_imap::imap_proto::{
    AttributeValue, MailboxDatum, MessageSection, Response, SectionPath, Status,
};
use async_imap::types::{Flag, NameAttribute};
use async_imap::{Authenticator, Client, Session};
use chrono::DateTime;
use mail_parser::{Address, AddressList, MessageParser};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::model::{AuthMethod, FolderRole, MessageHeader, Security, ServerConfig};
use crate::sync::uid_set;
use crate::{Error, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// For everything from the TLS handshake to the server's greeting, and again
/// for the login.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection on which nothing moves for this long counts as dead. A
/// laptop that slept or changed networks keeps sockets that never report an
/// error; without a limit a sync would wait on them for many minutes. Longer
/// than one IDLE wait, during which silence is normal.
pub(crate) const STALL_TIMEOUT: Duration = Duration::from_secs(150);

/// The header fields fetched for every message. Fetching only these instead
/// of the full header keeps the initial sync of large mailboxes small.
pub const HEADER_FIELDS: &str = "FROM TO CC REPLY-TO SUBJECT DATE MESSAGE-ID IN-REPLY-TO \
     REFERENCES LIST-ID LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST AUTHENTICATION-RESULTS";

/// Any byte stream an IMAP session can run over (plain TCP or TLS).
pub trait ImapIo: AsyncRead + AsyncWrite + Unpin + Send + Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> ImapIo for T {}

/// Fails reads and writes that make no progress for [`STALL_TIMEOUT`].
#[derive(Debug)]
struct StallGuard<S> {
    inner: S,
    /// Runs while a read or write is waiting.
    deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> StallGuard<S> {
    fn new(inner: S) -> Self {
        StallGuard {
            inner,
            deadline: None,
        }
    }

    fn watch<T>(
        &mut self,
        cx: &mut Context<'_>,
        progress: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if progress.is_ready() {
            self.deadline = None;
            return progress;
        }
        let deadline = self
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(STALL_TIMEOUT)));
        if deadline.as_mut().poll(cx).is_ready() {
            self.deadline = None;
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the server stopped answering",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for StallGuard<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        self.watch(cx, result)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for StallGuard<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.watch(cx, result)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        self.watch(cx, result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.watch(cx, result)
    }
}

pub type ImapSession = Session<Box<dyn ImapIo>>;

/// Server features that change how Halcyon syncs.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    pub idle: bool,
    pub condstore: bool,
    pub qresync: bool,
    pub special_use: bool,
    pub uidplus: bool,
    pub r#move: bool,
    /// Gmail's IMAP extensions (labels, thread ids).
    pub gmail: bool,
    pub raw: Vec<String>,
}

impl Capabilities {
    fn from_server(caps: &async_imap::types::Capabilities) -> Self {
        let raw: Vec<String> = caps
            .iter()
            .map(|c| match c {
                async_imap::types::Capability::Imap4rev1 => "IMAP4rev1".to_string(),
                async_imap::types::Capability::Auth(a) => format!("AUTH={a}"),
                async_imap::types::Capability::Atom(a) => a.to_string(),
            })
            .collect();
        let has = |name: &str| raw.iter().any(|c| c.eq_ignore_ascii_case(name));
        Capabilities {
            idle: has("IDLE"),
            condstore: has("CONDSTORE"),
            qresync: has("QRESYNC"),
            special_use: has("SPECIAL-USE"),
            uidplus: has("UIDPLUS"),
            r#move: has("MOVE"),
            gmail: has("X-GM-EXT-1"),
            raw,
        }
    }
}

/// Credentials for logging in.
pub enum Credentials {
    Password(String),
    /// An OAuth 2.0 access token.
    OAuth2(String),
}

struct XOAuth2<'a> {
    user: &'a str,
    token: &'a str,
}

impl Authenticator for XOAuth2<'_> {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> String {
        format!("user={}\x01auth=Bearer {}\x01\x01", self.user, self.token)
    }
}

fn tls_connector() -> Result<TlsConnector> {
    static CONFIG: OnceLock<std::result::Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            // Single broken system certificates must not break all connections.
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            return Err(format!(
                "no usable system root certificates ({:?})",
                native.errors
            ));
        }
        Ok(Arc::new(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ))
    });
    config.clone().map(TlsConnector::from).map_err(Error::Tls)
}

async fn tls_wrap(tcp: StallGuard<TcpStream>, host: &str) -> Result<Box<dyn ImapIo>> {
    let name = ServerName::try_from(host.to_string())
        .map_err(|e| Error::Tls(format!("invalid host name {host:?}: {e}")))?;
    let tls = tls_connector()?
        .connect(name, tcp)
        .await
        .map_err(|e| Error::Tls(e.to_string()))?;
    Ok(Box::new(tls))
}

async fn read_greeting(client: &mut Client<Box<dyn ImapIo>>) -> Result<()> {
    match client.read_response().await? {
        Some(_) => Ok(()),
        None => Err(Error::Other("server closed the connection".into())),
    }
}

/// Opens an unauthenticated connection with the configured security.
pub async fn connect(server: &ServerConfig) -> Result<Client<Box<dyn ImapIo>>> {
    server.validate()?;
    let tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((server.host.as_str(), server.port)),
    )
    .await
    .map_err(|_| {
        Error::Other(format!(
            "timeout connecting to {}:{}",
            server.host, server.port
        ))
    })??;
    in_time(
        server,
        HANDSHAKE_TIMEOUT,
        greet(server, StallGuard::new(tcp)),
    )
    .await
}

async fn in_time<T>(
    server: &ServerConfig,
    limit: Duration,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(Error::Other(format!(
            "timeout waiting for {}:{}",
            server.host, server.port
        )))
    })
}

async fn greet(
    server: &ServerConfig,
    tcp: StallGuard<TcpStream>,
) -> Result<Client<Box<dyn ImapIo>>> {
    match server.security {
        Security::Tls => {
            let mut client = Client::new(tls_wrap(tcp, &server.host).await?);
            read_greeting(&mut client).await?;
            Ok(client)
        }
        Security::StartTls => {
            let mut plain = Client::new(Box::new(tcp) as Box<dyn ImapIo>);
            read_greeting(&mut plain).await?;
            plain.run_command_and_check_ok("STARTTLS", None).await?;
            // The boxed stream is the one we put in; downcasting is
            // not possible through `dyn`, so re-wrap the raw stream instead.
            let raw = plain.into_inner();
            let tls = tls_connector()?
                .connect(
                    ServerName::try_from(server.host.clone())
                        .map_err(|e| Error::Tls(e.to_string()))?,
                    raw,
                )
                .await
                .map_err(|e| Error::Tls(e.to_string()))?;
            // No greeting after STARTTLS (RFC 3501, 6.2.1).
            Ok(Client::new(Box::new(tls) as Box<dyn ImapIo>))
        }
        Security::Plain => {
            let mut client = Client::new(Box::new(tcp) as Box<dyn ImapIo>);
            read_greeting(&mut client).await?;
            Ok(client)
        }
    }
}

/// Connects and logs in. Returns the session and the server's capabilities.
pub async fn login(
    server: &ServerConfig,
    credentials: &Credentials,
) -> Result<(ImapSession, Capabilities)> {
    let client = connect(server).await?;
    in_time(
        server,
        HANDSHAKE_TIMEOUT,
        authenticate(client, server, credentials),
    )
    .await
}

async fn authenticate(
    client: Client<Box<dyn ImapIo>>,
    server: &ServerConfig,
    credentials: &Credentials,
) -> Result<(ImapSession, Capabilities)> {
    let mut session = match (server.auth, credentials) {
        (AuthMethod::Password, Credentials::Password(pw)) => client
            .login(&server.username, pw)
            .await
            .map_err(|(e, _)| login_error(e))?,
        (AuthMethod::OAuth2, Credentials::OAuth2(token)) => client
            .authenticate(
                "XOAUTH2",
                XOAuth2 {
                    user: &server.username,
                    token,
                },
            )
            .await
            .map_err(|(e, _)| login_error(e))?,
        _ => {
            return Err(Error::Auth(
                "credentials do not match the account's authentication method".into(),
            ));
        }
    };
    let caps = Capabilities::from_server(&session.capabilities().await?);
    Ok((session, caps))
}

/// Tells a refused login from one that never got an answer. Only the first
/// says something about the password; a lost connection or a server that is
/// busy must not make anyone type it again.
fn login_error(e: ImapError) -> Error {
    // RFC 5530: the login may well be right, just not now.
    const LATER: [&str; 4] = ["[UNAVAILABLE]", "[INUSE]", "[SERVERBUG]", "[LIMIT]"];
    match e {
        ImapError::No(text) | ImapError::Bad(text) => {
            let upper = text.to_ascii_uppercase();
            if LATER.iter().any(|code| upper.contains(code)) {
                Error::Other(format!("the server takes no login right now: {text}"))
            } else {
                Error::Auth(text)
            }
        }
        e => Error::Imap(e),
    }
}

/// Runs a command, hands every untagged response to `on_response` and
/// reports a refusal (`NO`, `BAD`) as an error. async-imap's own FETCH,
/// STORE, SEARCH, LIST and EXPUNGE end quietly on a refusal, which looks
/// like success with an empty answer.
async fn run_checked(
    session: &mut ImapSession,
    command: &str,
    mut on_response: impl FnMut(&Response<'_>),
) -> Result<()> {
    let id = session.run_command(command).await?;
    while let Some(response) = session.read_response().await? {
        match response.parsed() {
            Response::Done {
                tag,
                status,
                outcome,
            } if *tag == id => {
                let text = outcome.information.as_deref().unwrap_or_default();
                return match status {
                    Status::Ok => Ok(()),
                    Status::No => Err(ImapError::No(text.to_string()).into()),
                    Status::Bad => Err(ImapError::Bad(text.to_string()).into()),
                    _ => Err(ImapError::ConnectionLost.into()),
                };
            }
            other => on_response(other),
        }
    }
    Err(ImapError::ConnectionLost.into())
}

/// Whether the server answered and refused (`NO`, `BAD`), as opposed to a
/// connection that broke: only a refusal says something about the command.
pub(crate) fn is_refusal(e: &Error) -> bool {
    matches!(
        e,
        Error::Imap(
            ImapError::No(_) | ImapError::Bad(_) | ImapError::Validate(_) | ImapError::Append
        )
    )
}

/// `UID SEARCH` in the selected mailbox.
pub(crate) async fn search(session: &mut ImapSession, query: &str) -> Result<HashSet<u32>> {
    let mut found = HashSet::new();
    run_checked(session, &format!("UID SEARCH {query}"), |r| {
        if let Response::MailboxData(MailboxDatum::Search(uids)) = r {
            found.extend(uids);
        }
    })
    .await?;
    Ok(found)
}

/// `UID STORE`, e.g. with `+FLAGS.SILENT (\Seen)`.
pub(crate) async fn store_flags(session: &mut ImapSession, uids: &str, change: &str) -> Result<()> {
    run_checked(session, &format!("UID STORE {uids} {change}"), |_| {}).await
}

/// Removes messages marked as deleted: those of a UID set (UIDPLUS), or all.
pub(crate) async fn expunge(session: &mut ImapSession, uids: Option<&str>) -> Result<()> {
    let command = match uids {
        Some(uids) => format!("UID EXPUNGE {uids}"),
        None => "EXPUNGE".to_string(),
    };
    run_checked(session, &command, |_| {}).await
}

/// What a `FETCH` response says about one message.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    pub uid: u32,
    /// As stored by Halcyon (see [`flag_name`]).
    pub flags: Vec<String>,
    pub size: Option<u32>,
    date: Option<i64>,
    header: Option<Vec<u8>>,
    body: Option<Vec<u8>>,
}

impl Fetched {
    fn from_attributes(attributes: &[AttributeValue<'_>]) -> Option<Self> {
        let mut message = Fetched::default();
        for attribute in attributes {
            match attribute {
                AttributeValue::Uid(uid) => message.uid = *uid,
                AttributeValue::Flags(flags) => {
                    message.flags = flags
                        .iter()
                        .filter_map(|f| flag_name(&Flag::from(f.as_ref())))
                        .collect();
                }
                AttributeValue::Rfc822Size(size) => message.size = Some(*size),
                AttributeValue::InternalDate(date) => {
                    message.date = DateTime::parse_from_str(date.trim(), "%d-%b-%Y %H:%M:%S %z")
                        .ok()
                        .map(|d| d.timestamp());
                }
                AttributeValue::BodySection {
                    section: Some(SectionPath::Full(MessageSection::Header)),
                    data,
                    ..
                } => message.header = data.as_ref().map(|d| d.to_vec()),
                AttributeValue::BodySection {
                    section: None,
                    data,
                    ..
                } => message.body = data.as_ref().map(|d| d.to_vec()),
                _ => {}
            }
        }
        // Without a UID it is a notice about some other message.
        (message.uid != 0).then_some(message)
    }
}

/// `UID FETCH`. Servers answer `NO` when they cannot read one of the
/// messages, often after delivering the others, so what did arrive comes
/// along with the refusal.
pub(crate) async fn fetch(
    session: &mut ImapSession,
    uids: &str,
    query: &str,
) -> Result<(Vec<Fetched>, Option<Error>)> {
    let mut messages = Vec::new();
    let done = run_checked(session, &format!("UID FETCH {uids} {query}"), |r| {
        if let Response::Fetch(_, attributes) = r {
            messages.extend(Fetched::from_attributes(attributes));
        }
    })
    .await;
    match done {
        Ok(()) => Ok((messages, None)),
        Err(e) if is_refusal(&e) => Ok((messages, Some(e))),
        Err(e) => Err(e),
    }
}

/// So many refusals in a row are not about damaged messages any more.
const GIVE_UP_AFTER: usize = 20;

/// Fetches messages although the server may choke on some of them: after a
/// refusal the missing ones are asked for one by one, so that a single
/// damaged message does not hide the others. Those the server still refuses
/// are left out. `complete` tells whether a response has what was asked for;
/// servers mix in notices about changed flags.
async fn fetch_each(
    session: &mut ImapSession,
    uids: &[u32],
    query: &str,
    complete: fn(&Fetched) -> bool,
) -> Result<Vec<Fetched>> {
    let (mut messages, refusal) = fetch(session, &uid_set(uids), query).await?;
    messages.retain(complete);
    if refusal.is_none() {
        return Ok(messages);
    }
    let there: HashSet<u32> = messages.iter().map(|m| m.uid).collect();
    let mut refused_in_a_row = 0;
    for uid in uids.iter().filter(|uid| !there.contains(uid)) {
        let refusal = if uids.len() == 1 {
            // Just asked for exactly this one.
            refusal.as_ref().map(ToString::to_string)
        } else {
            let (single, refusal) = fetch(session, &uid.to_string(), query).await?;
            messages.extend(single.into_iter().filter(complete));
            match refusal {
                Some(e) if refused_in_a_row + 1 >= GIVE_UP_AFTER => return Err(e),
                refusal => refusal.map(|e| e.to_string()),
            }
        };
        match refusal {
            Some(error) => {
                tracing::warn!(uid, error, "the server cannot deliver a message");
                refused_in_a_row += 1;
            }
            None => refused_in_a_row = 0,
        }
    }
    Ok(messages)
}

/// Fetches flags, size and the header fields Halcyon keeps.
pub(crate) async fn fetch_headers(
    session: &mut ImapSession,
    uids: &[u32],
) -> Result<Vec<MessageHeader>> {
    let query =
        format!("(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS ({HEADER_FIELDS})])");
    let messages = fetch_each(session, uids, &query, |m| m.size.is_some()).await?;
    Ok(messages.into_iter().map(header_from_fetched).collect())
}

/// Downloads complete messages (`BODY.PEEK[]`, which leaves them unread) of
/// the selected mailbox. Messages the server cannot deliver are missing.
pub(crate) async fn fetch_bodies(
    session: &mut ImapSession,
    uids: &[u32],
) -> Result<Vec<(u32, Vec<u8>)>> {
    let messages = fetch_each(session, uids, BODY_QUERY, |m| m.body.is_some()).await?;
    Ok(messages
        .into_iter()
        .filter_map(|m| Some((m.uid, m.body?)))
        .collect())
}

/// Tries to log in with the given settings and logs out again.
///
/// Used to verify guessed configurations during account setup.
pub async fn probe(server: &ServerConfig, credentials: &Credentials) -> Result<Capabilities> {
    let (mut session, caps) = login(server, credentials).await?;
    let _ = session.logout().await;
    Ok(caps)
}

const BODY_QUERY: &str = "(UID BODY.PEEK[])";

/// Downloads one complete message of the selected mailbox; `None` if it is
/// gone. A refusal is an error here: someone is waiting for this message.
pub(crate) async fn fetch_body(session: &mut ImapSession, uid: u32) -> Result<Option<Vec<u8>>> {
    let (messages, refusal) = fetch(session, &uid.to_string(), BODY_QUERY).await?;
    let body = messages
        .into_iter()
        .filter(|m| m.uid == uid)
        .find_map(|m| m.body);
    match (body, refusal) {
        (None, Some(e)) => Err(e),
        (body, _) => Ok(body),
    }
}

/// A folder as reported by `LIST`.
#[derive(Clone, Debug)]
pub struct RemoteFolder {
    pub path: String,
    pub delimiter: Option<String>,
    pub role: Option<FolderRole>,
    pub selectable: bool,
}

pub async fn list_folders(session: &mut ImapSession) -> Result<Vec<RemoteFolder>> {
    let mut folders = Vec::new();
    run_checked(session, "LIST \"\" \"*\"", |r| {
        if let Response::MailboxData(MailboxDatum::List(entry)) = r {
            let delimiter = entry.delimiter.as_deref();
            folders.push(RemoteFolder {
                path: entry.name.to_string(),
                delimiter: delimiter.map(str::to_string),
                role: folder_role(&entry.name_attributes, &entry.name, delimiter),
                selectable: !entry.name_attributes.contains(&NameAttribute::NoSelect),
            });
        }
    })
    .await?;
    Ok(folders)
}

fn folder_role(
    attributes: &[NameAttribute<'_>],
    name: &str,
    delimiter: Option<&str>,
) -> Option<FolderRole> {
    attributes
        .iter()
        .find_map(|a| match a {
            NameAttribute::Sent => Some(FolderRole::Sent),
            NameAttribute::Drafts => Some(FolderRole::Drafts),
            NameAttribute::Trash => Some(FolderRole::Trash),
            NameAttribute::Junk => Some(FolderRole::Junk),
            NameAttribute::Archive => Some(FolderRole::Archive),
            NameAttribute::All => Some(FolderRole::All),
            NameAttribute::Flagged => Some(FolderRole::Flagged),
            _ => None,
        })
        .or_else(|| FolderRole::guess_from_name(name, delimiter))
}

fn header_from_fetched(message: Fetched) -> MessageHeader {
    let mut header = parse_header_block(message.header.as_deref().unwrap_or_default());
    header.uid = message.uid;
    header.flags = message.flags;
    header.size = message.size;
    header.date = header.date.or(message.date);
    header
}

/// Whether a `SELECT` response allows client-defined keywords: the server
/// announces `\*` in `PERMANENTFLAGS` (RFC 3501 §7.1). Servers with a fixed
/// keyword list or none at all would reject `STORE +FLAGS ($Keyword)`.
///
/// Only meaningful for a read-write `SELECT`; `EXAMINE` reports an empty
/// list on most servers.
pub fn allows_keywords(permanent_flags: &[Flag<'_>]) -> bool {
    permanent_flags.iter().any(|f| matches!(f, Flag::MayCreate))
}

fn flag_name(flag: &Flag<'_>) -> Option<String> {
    Some(match flag {
        Flag::Seen => "\\Seen".into(),
        Flag::Answered => "\\Answered".into(),
        Flag::Flagged => "\\Flagged".into(),
        Flag::Deleted => "\\Deleted".into(),
        Flag::Draft => "\\Draft".into(),
        // \Recent is session-specific and meaningless once stored.
        Flag::Recent | Flag::MayCreate => return None,
        Flag::Custom(c) => c.to_string(),
    })
}

/// Parses a raw RFC 5322 header block into the fields Halcyon keeps.
pub fn parse_header_block(raw: &[u8]) -> MessageHeader {
    let raw = crate::body::repair_header_bytes(raw);
    let Some(msg) = MessageParser::new().parse_headers(&*raw) else {
        return MessageHeader::default();
    };
    let text_list = |list: Option<mail_parser::TextList<'_>>| -> Vec<String> {
        list.map(|l| {
            (0..l.len())
                .filter_map(|i| l.get(i))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    };
    let headers = msg.headers();
    let raw_header = |name: &str| {
        headers
            .get(name)
            .map(|h| String::from_utf8_lossy(h.raw_value()).into_owned())
    };
    let from = msg.from().and_then(|l| l.first());

    MessageHeader {
        uid: 0,
        message_id: msg.message_id().map(str::to_string),
        in_reply_to: text_list(msg.in_reply_to()).into_iter().next(),
        references: text_list(msg.references()),
        subject: msg.subject().map(str::to_string),
        from_name: from.as_ref().and_then(|m| m.name()).map(str::to_string),
        from_addr: from
            .as_ref()
            .and_then(|m| m.address())
            .map(str::to_lowercase),
        reply_to: msg
            .reply_to()
            .and_then(|l| l.first())
            .and_then(|m| m.address().map(str::to_lowercase)),
        to: addresses(msg.to()),
        cc: addresses(msg.cc()),
        date: msg.date().map(|d| d.to_timestamp()),
        size: None,
        flags: Vec::new(),
        list_id: raw_header("List-ID").and_then(|v| angle_items(&v).into_iter().next()),
        list_unsubscribe: raw_header("List-Unsubscribe")
            .map(|v| angle_items(&v))
            .unwrap_or_default(),
        list_unsubscribe_post: raw_header("List-Unsubscribe-Post")
            .is_some_and(|v| v.contains("List-Unsubscribe=One-Click")),
        dmarc_pass: has_dmarc_pass(
            headers,
            from.as_ref()
                .and_then(|m| m.address())
                .and_then(|a| a.rsplit_once('@').map(|(_, d)| d)),
        ),
    }
}

/// Whether the receiving server attested `dmarc=pass` for the sender.
///
/// Only the **topmost** `Authentication-Results` header counts: it is the
/// one the user's provider added on receipt (RFC 8601, section 5). Anything
/// below it came with the message and can be forged by the sender – a
/// phishing mail could simply include `dmarc=pass` itself. The verdict must
/// also be about the domain shown in `From`.
fn has_dmarc_pass(headers: mail_parser::Headers<'_>, from_domain: Option<&str>) -> bool {
    let Some(topmost) = headers.iter().find(|h| {
        h.name()
            .as_str()
            .eq_ignore_ascii_case("Authentication-Results")
    }) else {
        return false;
    };
    let value = String::from_utf8_lossy(topmost.raw_value());
    let results = auth_results(&value);
    results.iter().any(|r| is_dmarc_pass(r, from_domain))
        || results.iter().any(|r| is_aligned_dkim_pass(r, from_domain))
}

/// Splits the value of an `Authentication-Results` header into its results,
/// each as lower-case `key=value` tokens; the server name in front is dropped.
///
/// Comments and quoted strings (RFC 8601, section 2.2) may hold `;` and
/// `key=value` themselves: OpenDKIM writes `(2048-bit key; unprotected)`, and
/// a quoted address is the sender's own text. Neither may start a new result.
/// An unclosed comment swallows the rest, so broken input never vouches.
fn auth_results(value: &str) -> Vec<Vec<String>> {
    fn end_token(clause: &mut Vec<String>, token: &mut String) {
        if !token.is_empty() {
            clause.push(std::mem::take(token).to_lowercase());
        }
    }

    let mut results = Vec::new();
    let mut clause = Vec::new();
    let mut token = String::new();
    let mut comment_depth = 0u32;
    let mut quoted = false;
    // White space (or a comment) was seen; `=` still joins across it.
    let mut gap = false;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if comment_depth > 0 {
            match c {
                '\\' => _ = chars.next(),
                '(' => comment_depth += 1,
                ')' => comment_depth -= 1,
                _ => {}
            }
            continue;
        }
        if quoted {
            match c {
                '\\' => token.extend(chars.next()),
                '"' => quoted = false,
                _ => token.push(c),
            }
            continue;
        }
        match c {
            '(' => {
                comment_depth = 1;
                gap = true;
            }
            ';' => {
                end_token(&mut clause, &mut token);
                results.push(std::mem::take(&mut clause));
                gap = false;
            }
            c if c.is_whitespace() => gap = true,
            c => {
                if gap && c != '=' && !token.ends_with('=') {
                    end_token(&mut clause, &mut token);
                }
                gap = false;
                if c == '"' {
                    quoted = true;
                } else {
                    token.push(c);
                }
            }
        }
    }
    end_token(&mut clause, &mut token);
    results.push(clause);
    results.remove(0);
    results
}

/// The value of `key` in one result, e.g. `header.d`.
fn auth_property<'a>(result: &'a [String], key: &str) -> Option<&'a str> {
    result
        .iter()
        .filter_map(|token| token.split_once('='))
        .find_map(|(k, v)| (k == key && !v.is_empty()).then_some(v))
}

fn is_dmarc_pass(result: &[String], from_domain: Option<&str>) -> bool {
    result.first().is_some_and(|t| t == "dmarc=pass")
        && match auth_property(result, "header.from") {
            Some(claimed) => from_domain.is_some_and(|d| d.eq_ignore_ascii_case(claimed)),
            // No header.from given: the receiving server checked the From
            // domain by definition of DMARC.
            None => true,
        }
}

/// Many providers (e.g. T-Online, Postfix/OpenDKIM) write `dkim=pass` with
/// `header.d=` or `header.i=` in `Authentication-Results` without a separate
/// `dmarc=pass` clause. An aligned `dkim=pass` in the topmost header equally
/// proves the `From` domain is authentic.
fn is_aligned_dkim_pass(result: &[String], from_domain: Option<&str>) -> bool {
    let Some(from_domain) = from_domain.map(str::trim).filter(|d| !d.is_empty()) else {
        return false;
    };
    let signer = auth_property(result, "header.d")
        .or_else(|| auth_property(result, "header.i"))
        .map(|v| v.rsplit_once('@').map_or(v, |(_, domain)| domain));
    result.first().is_some_and(|t| t == "dkim=pass")
        && signer.is_some_and(|d| domains_aligned(d, from_domain))
}

fn domains_aligned(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    match (
        crate::brand::extract_brand_domain(&format!("a@{a}")),
        crate::brand::extract_brand_domain(&format!("a@{b}")),
    ) {
        (Some(ba), Some(bb)) => ba.eq_ignore_ascii_case(&bb),
        _ => false,
    }
}

fn addresses(list: Option<AddressList<'_>>) -> Vec<String> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.iter()
        .flat_map(|a| match a {
            Address::Mailbox(m) => vec![m],
            Address::Group(g) => g.mailboxes().collect(),
        })
        .filter_map(|m| {
            let addr = m.address()?.to_lowercase();
            Some(match m.name() {
                Some(name) if !name.is_empty() => format!("{name} <{addr}>"),
                _ => addr,
            })
        })
        .collect()
}

/// The `Bcc` of a raw message. Only the user's own drafts have one, so it is
/// not part of [`MessageHeader`].
pub(crate) fn bcc_addresses(raw: &[u8]) -> Vec<String> {
    MessageParser::new()
        .parse(raw)
        .map(|msg| addresses(msg.bcc()))
        .unwrap_or_default()
}

/// Extracts the `<...>` items of headers like List-Unsubscribe and List-ID.
fn angle_items(value: &str) -> Vec<String> {
    let unfolded = value.replace(['\r', '\n'], "");
    unfolded
        .split('<')
        .skip(1)
        .filter_map(|part| {
            part.split_once('>')
                .map(|(item, _)| item.trim().to_string())
        })
        .filter(|item| !item.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_support_comes_from_permanentflags() {
        // As the parser builds them from `[PERMANENTFLAGS (\Seen \*)]`.
        let open: Vec<Flag<'static>> = ["\\Seen", "\\Deleted", "\\*"]
            .into_iter()
            .map(|s| Flag::from(s.to_string()))
            .collect();
        assert!(allows_keywords(&open));
        // A fixed list of keywords does not let us invent new ones.
        let fixed: Vec<Flag<'static>> = ["\\Seen", "$Junk"]
            .into_iter()
            .map(|s| Flag::from(s.to_string()))
            .collect();
        assert!(!allows_keywords(&fixed));
        // Read-only EXAMINE: `[PERMANENTFLAGS ()]`.
        assert!(!allows_keywords(&[]));
    }

    #[test]
    fn parses_newsletter_headers() {
        let raw = b"From: =?UTF-8?Q?M=C3=BCller_Shop?= <News@Shop.Example>\r\n\
To: Max <max@example.org>, team: a@example.org, b@example.org;\r\n\
Subject: =?UTF-8?B?RGVpbmUgV29jaGUg4piA?=\r\n\
Date: Tue, 10 Nov 2026 08:15:00 +0100\r\n\
Message-ID: <abc@shop.example>\r\n\
References: <r1@x> <r2@x>\r\n\
In-Reply-To: <r2@x>\r\n\
List-ID: Shop News <news.shop.example>\r\n\
List-Unsubscribe: <mailto:unsub@shop.example?subject=stop>,\r\n <https://shop.example/u/123>\r\n\
List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
        let h = parse_header_block(raw);
        assert_eq!(h.from_name.as_deref(), Some("Müller Shop"));
        assert_eq!(h.from_addr.as_deref(), Some("news@shop.example"));
        assert_eq!(h.subject.as_deref(), Some("Deine Woche ☀"));
        assert_eq!(
            h.to,
            ["Max <max@example.org>", "a@example.org", "b@example.org"]
        );
        assert_eq!(h.message_id.as_deref(), Some("abc@shop.example"));
        assert_eq!(h.references, ["r1@x", "r2@x"]);
        assert_eq!(h.in_reply_to.as_deref(), Some("r2@x"));
        assert_eq!(h.date, Some(1_794_294_900));
        assert_eq!(h.list_id.as_deref(), Some("news.shop.example"));
        assert_eq!(
            h.list_unsubscribe,
            [
                "mailto:unsub@shop.example?subject=stop",
                "https://shop.example/u/123"
            ]
        );
        assert!(h.list_unsubscribe_post);
        assert!(!h.dmarc_pass);
    }

    #[test]
    fn forged_authentication_results_below_the_providers_do_not_count() {
        // The provider's header (topmost) says fail; the sender added a
        // fake "pass" further down.
        let raw = b"Authentication-Results: mx.provider.example; dmarc=fail header.from=paypal.example\r\n\
From: Service <service@paypal.example>\r\n\
Authentication-Results: mx.provider.example; dmarc=pass header.from=paypal.example\r\n\r\n";
        assert!(!parse_header_block(raw).dmarc_pass);

        // A pass for a different domain does not vouch for the From domain.
        let raw =
            b"Authentication-Results: mx.provider.example; dmarc=pass header.from=evil.example\r\n\
From: Service <service@paypal.example>\r\n\r\n";
        assert!(!parse_header_block(raw).dmarc_pass);

        let raw = b"Authentication-Results: mx.provider.example; dkim=pass; dmarc=pass (p=reject) header.from=paypal.example\r\n\
From: Service <service@PayPal.example>\r\n\r\n";
        assert!(parse_header_block(raw).dmarc_pass);
    }

    #[test]
    fn detects_dmarc_pass_only_on_valid_clauses() {
        let raw_pass = b"From: Info <info@shop.example>\r\n\
Authentication-Results: mx.example.org; dkim=pass; spf=pass; dmarc=pass (p=REJECT) header.from=shop.example\r\n\r\n";
        assert!(parse_header_block(raw_pass).dmarc_pass);

        let raw_fail = b"From: Info <info@shop.example>\r\n\
Authentication-Results: mx.example.org; dkim=fail; dmarc=fail header.from=shop.example\r\n\r\n";
        assert!(!parse_header_block(raw_fail).dmarc_pass);

        let raw_spoofed_prefix = b"From: Info <info@shop.example>\r\n\
Authentication-Results: mx.example.org; x-dmarc=pass; dmarc=bestguesspass\r\n\r\n";
        assert!(!parse_header_block(raw_spoofed_prefix).dmarc_pass);

        // T-Online / Postfix style: dkim=pass with aligned header.d= and no dmarc= clause.
        let raw_dkim_aligned = b"From: Kleinanzeigen <noreply@mail.kleinanzeigen.de>\r\n\
Authentication-Results: mxf9b1;\r\n\tdkim=pass header.d=mail.kleinanzeigen.de;\r\n\tspf=pass smtp.mailfrom=bounces@em1295.mail.kleinanzeigen.de\r\n\r\n";
        assert!(parse_header_block(raw_dkim_aligned).dmarc_pass);

        // Unaligned dkim=pass (e.g. mailing list / forwarder) must NOT pass.
        let raw_dkim_unaligned = b"From: Info <info@shop.example>\r\n\
Authentication-Results: mailin24.t-online.de;\r\n\tdkim=pass (2048-bit key) header.d=googlegroups.com header.i=@googlegroups.com\r\n\r\n";
        assert!(!parse_header_block(raw_dkim_unaligned).dmarc_pass);
    }

    #[test]
    fn comments_and_quotes_do_not_split_authentication_results() {
        let passes = |results: &str| {
            let raw = format!(
                "Authentication-Results: mx.example.org; {results}\r\n\
From: Shop <info@news.shop.example>\r\n\r\n"
            );
            parse_header_block(raw.as_bytes()).dmarc_pass
        };
        // OpenDKIM adds what DNSSEC said about the key, after a semicolon.
        assert!(passes(
            "dkim=pass (2048-bit key; unprotected) header.d=shop.example header.i=@shop.example"
        ));
        assert!(passes(
            "dkim=pass\r\n\t(2048-bit key (rsa); secure)\r\n\theader.d=\"shop.example\""
        ));
        assert!(passes("spf=none; dkim = pass header.i=@shop.example"));
        assert!(passes(
            "dmarc=pass (p=none; dis=none) header.from=news.shop.example"
        ));
        assert!(!passes(
            "dkim=fail (2048-bit key; unprotected) header.d=shop.example"
        ));
        assert!(!passes(
            "dkim=pass (2048-bit key; unprotected) header.d=other.example"
        ));

        // What a comment or a quoted address says is no result of the server.
        assert!(!passes("spf=fail (x; dkim=pass header.d=shop.example)"));
        assert!(!passes("spf=fail (x; dmarc=pass"));
        assert!(!passes(
            "spf=pass smtp.mailfrom=\"x; dkim=pass header.d=shop.example\"@evil.example"
        ));
        assert!(!passes(
            "dkim=pass header.i=\"a header.d=shop.example\"@evil.example"
        ));
    }

    #[test]
    fn tolerates_empty_or_broken_headers() {
        let h = parse_header_block(b"");
        assert!(h.subject.is_none());
        let h = parse_header_block(b"Subject\r\nFrom: <<>>\r\n\r\n");
        // Garbage in must not panic; whatever comes out is never an address.
        assert!(
            h.from_addr.as_deref().is_none_or(|a| !a.contains('@')),
            "{:?}",
            h.from_addr
        );
    }
}
