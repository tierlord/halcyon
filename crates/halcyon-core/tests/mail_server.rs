//! Sync and delivery against a real IMAP server (Dovecot) with connections
//! that break or go silent, and a scripted SMTP server.
//!
//! Needs `dovecot` (Debian/Ubuntu: `dovecot-imapd`). Without it the tests are
//! skipped, unless `HALCYON_REQUIRE_DOVECOT` is set, as on GitHub.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use halcyon_core::Result;
use halcyon_core::imap::{self, Credentials, ImapSession};
use halcyon_core::model::{Account, AuthMethod, FolderRole, Security, ServerConfig};
use halcyon_core::outbox::{self, CredentialSource, OutboxEvent};
use halcyon_core::reply::Recipient;
use halcyon_core::send::{self, Draft};
use halcyon_core::store::Store;
use halcyon_core::sync;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const FULL: &str =
    "IMAP4rev1 IDLE UIDPLUS MOVE CONDSTORE SPECIAL-USE LITERAL+ ENABLE NAMESPACE UNSELECT";
/// A server without the extensions that make deleting and moving safe.
const BASIC: &str = "IMAP4rev1 IDLE SPECIAL-USE LITERAL+ NAMESPACE";

// ----- servers ---------------------------------------------------------------

struct Dovecot {
    process: Child,
    port: u16,
    _dir: tempfile::TempDir,
}

impl Drop for Dovecot {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.process.id().to_string())
            .status();
        let _ = self.process.wait();
    }
}

fn dovecot_binary() -> Option<PathBuf> {
    let found = ["/usr/sbin/dovecot", "/usr/bin/dovecot"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists());
    if found.is_none() && std::env::var_os("HALCYON_REQUIRE_DOVECOT").is_some() {
        panic!("dovecot is not installed");
    }
    found
}

fn id(args: &[&str]) -> String {
    let out = Command::new("id").args(args).output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

impl Dovecot {
    async fn start(capabilities: &str) -> Option<Self> {
        let binary = dovecot_binary()?;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().display().to_string();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // Dovecot refuses to handle mail as root.
        let as_root = id(&["-u"]) == "0";
        let (user, group) = if as_root {
            ("nobody".to_string(), id(&["-gn", "nobody"]))
        } else {
            (id(&["-un"]), id(&["-gn"]))
        };
        std::fs::create_dir(dir.path().join("mail")).unwrap();
        if as_root {
            Command::new("chown")
                .args([&format!("{user}:{group}"), &format!("{base}/mail")])
                .status()
                .unwrap();
            Command::new("chmod").args(["755", &base]).status().unwrap();
        }
        let config = format!(
            "protocols = imap
listen = 127.0.0.1
base_dir = {base}/run
state_dir = {base}/state
log_path = {base}/log
ssl = no
disable_plaintext_auth = no
default_internal_user = {user}
default_internal_group = {group}
default_login_user = {user}
first_valid_uid = 1
first_valid_gid = 1
mail_max_userip_connections = 100
mail_location = maildir:{base}/mail/box
imap_capability = {capabilities}
service imap-login {{
  chroot =
  inet_listener imap {{
    port = {port}
  }}
  inet_listener imaps {{
    port = 0
  }}
}}
service anvil {{
  chroot =
}}
passdb {{
  driver = static
  args = password=geheim
}}
userdb {{
  driver = static
  args = uid={user} gid={group} home={base}/mail
}}
namespace inbox {{
  inbox = yes
  separator = /
  mailbox Trash {{
    auto = create
    special_use = \\Trash
  }}
  mailbox Sent {{
    auto = create
    special_use = \\Sent
  }}
  mailbox Drafts {{
    auto = create
    special_use = \\Drafts
  }}
  mailbox Projekt {{
    auto = create
  }}
}}
"
        );
        let file = dir.path().join("dovecot.conf");
        std::fs::write(&file, config).unwrap();
        let process = Command::new(binary)
            .args(["-F", "-c"])
            .arg(&file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Dovecot {
            process,
            port,
            _dir: dir,
        };
        for _ in 0..100 {
            if imap::probe(&config_for(port), &password()).await.is_ok() {
                return Some(server);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let log = std::fs::read_to_string(format!("{base}/log")).unwrap_or_default();
        panic!("dovecot did not start:\n{log}");
    }

    /// A direct connection, past the proxy.
    async fn session(&self) -> ImapSession {
        imap::login(&config_for(self.port), &password())
            .await
            .unwrap()
            .0
    }

    async fn append(&self, folder: &str, subjects: impl IntoIterator<Item = String>) {
        let mut s = self.session().await;
        for subject in subjects {
            let mail = format!(
                "From: anna@example.org\r\nTo: max@example.org\r\nSubject: {subject}\r\n\
                 Date: Tue, 22 Dec 2026 10:00:00 +0100\r\nMessage-ID: <{subject}@example.org>\r\n\r\nText {subject}\r\n"
            );
            s.append(folder, None, None, mail).await.unwrap();
        }
        s.logout().await.unwrap();
    }

    async fn uids(&self, folder: &str, query: &str) -> BTreeSet<u32> {
        let mut s = self.session().await;
        s.select(folder).await.unwrap();
        s.uid_search(query).await.unwrap().into_iter().collect()
    }
}

fn config_for(port: u16) -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".into(),
        port,
        security: Security::Plain,
        username: "max".into(),
        auth: AuthMethod::Password,
    }
}

fn password() -> Credentials {
    Credentials::Password("geheim".into())
}

/// Sits between Halcyon and the server and spoils the connection on demand.
#[derive(Clone)]
struct Proxy {
    port: u16,
    /// Bytes from the server after which a connection is cut.
    cut_after: Arc<AtomicUsize>,
    /// Nothing passes any more, but the connection stays open – what a
    /// laptop sees after waking up in another network.
    silent: Arc<AtomicBool>,
}

impl Proxy {
    async fn start(target: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Proxy {
            port: listener.local_addr().unwrap().port(),
            cut_after: Arc::new(AtomicUsize::new(usize::MAX)),
            silent: Arc::default(),
        };
        let p = proxy.clone();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let p = p.clone();
                tokio::spawn(async move {
                    let mut server = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                    let mut left = p.cut_after.load(Ordering::SeqCst);
                    let (mut up, mut down) = ([0u8; 4096], [0u8; 4096]);
                    loop {
                        let (to_server, n) = tokio::select! {
                            r = client.read(&mut up) => (true, r.unwrap_or(0)),
                            r = server.read(&mut down) => (false, r.unwrap_or(0)),
                        };
                        if n == 0 {
                            return;
                        }
                        if p.silent.load(Ordering::SeqCst) {
                            continue;
                        }
                        if to_server {
                            if server.write_all(&up[..n]).await.is_err() {
                                return;
                            }
                        } else {
                            let pass = n.min(left);
                            let _ = client.write_all(&down[..pass]).await;
                            left -= pass;
                            if left == 0 {
                                return;
                            }
                        }
                    }
                });
            }
        });
        proxy
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Smtp {
    Accept,
    RejectForever,
    RejectForNow,
}

#[derive(Clone)]
struct SmtpServer {
    port: u16,
    mode: Arc<Mutex<Smtp>>,
    received: Arc<Mutex<Vec<String>>>,
    greetings: Arc<Mutex<Vec<String>>>,
}

impl SmtpServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = SmtpServer {
            port: listener.local_addr().unwrap().port(),
            mode: Arc::new(Mutex::new(Smtp::Accept)),
            received: Arc::default(),
            greetings: Arc::default(),
        };
        let s = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = s.clone();
                tokio::spawn(async move { s.talk(stream).await });
            }
        });
        server
    }

    async fn talk(&self, stream: TcpStream) -> Option<()> {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        write.write_all(b"220 test\r\n").await.ok()?;
        while let Some(line) = lines.next_line().await.ok()? {
            let mode = *self.mode.lock().unwrap();
            let answer = match line.split(' ').next().unwrap_or("") {
                "EHLO" => {
                    self.greetings.lock().unwrap().push(line);
                    "250-test\r\n250 AUTH PLAIN LOGIN"
                }
                "AUTH" => "235 ok",
                "RCPT" if mode == Smtp::RejectForever => "550 no such user",
                "RCPT" if mode == Smtp::RejectForNow => "451 try again later",
                "DATA" => {
                    write.write_all(b"354 go\r\n").await.ok()?;
                    let mut mail = String::new();
                    loop {
                        let l = lines.next_line().await.ok()??;
                        if l == "." {
                            break;
                        }
                        mail += &l;
                        mail += "\n";
                    }
                    self.received.lock().unwrap().push(mail);
                    "250 queued"
                }
                "QUIT" => "221 bye",
                _ => "250 ok",
            };
            write
                .write_all(format!("{answer}\r\n").as_bytes())
                .await
                .ok()?;
        }
        Some(())
    }
}

// ----- helpers ---------------------------------------------------------------

fn add_account(store: &Store, imap_port: u16, smtp_port: Option<u16>) -> Account {
    store
        .add_account(&Account {
            id: 0,
            email: "max@example.org".into(),
            display_name: None,
            imap: config_for(imap_port),
            smtp: smtp_port.map(config_for),
        })
        .unwrap()
}

async fn full_sync(store: &mut Store, account: &Account) -> Result<sync::SyncReport> {
    sync::sync_account(store, account, &password(), |_| {}).await
}

fn folder(store: &Store, account: &Account, path: &str) -> i64 {
    store
        .folder_by_path(account.id, path)
        .unwrap()
        .unwrap_or_else(|| panic!("no folder {path}"))
        .id
}

fn local_uids(store: &Store, folder: i64) -> BTreeSet<u32> {
    let mails = store.folder_messages(folder, 10_000).unwrap();
    mails.iter().map(|m| m.header.uid).collect()
}

fn local_id(store: &Store, folder: i64, subject: &str) -> i64 {
    store
        .folder_messages(folder, 10_000)
        .unwrap()
        .into_iter()
        .find(|m| m.header.subject.as_deref() == Some(subject))
        .unwrap_or_else(|| panic!("no mail {subject:?}"))
        .id
}

struct Fixed;

impl CredentialSource for Fixed {
    async fn smtp(&self, _: &Account) -> Result<Option<Credentials>> {
        Ok(Some(password()))
    }
    async fn imap(&self, _: &Account) -> Result<Credentials> {
        Ok(password())
    }
}

fn queue_mail(store: &Store, account: &Account, at: i64) -> i64 {
    let draft = Draft {
        account_id: account.id,
        to: vec![Recipient {
            name: None,
            address: "anna@example.org".into(),
        }],
        subject: "Hallo".into(),
        body: "Text".into(),
        ..Default::default()
    };
    let built = send::build(&draft, &[], account, std::time::SystemTime::now()).unwrap();
    // `created_at` is the real clock; the tests count from there.
    store.queue_outgoing(&draft, &built, at).unwrap()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Works through the outbox as of `now` and returns what happened.
async fn run_outbox(store: &mut Store, now: i64) -> Vec<OutboxEvent> {
    let mut events = Vec::new();
    while outbox::step(store, &Fixed, now, |e| events.push(e))
        .await
        .unwrap()
    {}
    events
}

fn state(store: &Store) -> Vec<String> {
    let list = store.outbox().unwrap();
    list.into_iter().map(|e| e.state).collect()
}

macro_rules! dovecot {
    ($caps:expr) => {
        match Dovecot::start($caps).await {
            Some(d) => d,
            None => {
                eprintln!("skipped: dovecot is not installed");
                return;
            }
        }
    };
}

// ----- sync ------------------------------------------------------------------

/// Cuts the connection at many different places while mail is loaded, read
/// and deleted. In the end both sides agree and no mail is gone.
async fn survives_cuts(capabilities: &str) {
    let server = dovecot!(capabilities);
    server
        .append("INBOX", (1..=20).map(|i| format!("mail{i}")))
        .await;
    let proxy = Proxy::start(server.port).await;
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, proxy.port, None);
    full_sync(&mut store, &account).await.unwrap();
    server
        .append("INBOX", (21..=40).map(|i| format!("mail{i}")))
        .await;

    let mut broken = 0;
    for step in 0..60 {
        proxy.cut_after.store(200 + step * 97, Ordering::SeqCst);
        if full_sync(&mut store, &account)
            .await
            .is_ok_and(|r| r.failed_folders.is_empty())
        {
            continue;
        }
        broken += 1;
        // The user goes on working on whatever is there.
        if step % 4 == 3
            && let Some(inbox) = store.folder_by_path(account.id, "INBOX").unwrap()
            && let [first, second, ..] = &store.folder_messages(inbox.id, 2).unwrap()[..]
            && store.folder_by_path(account.id, "Trash").unwrap().is_some()
        {
            store.queue_flag(&[second.id], "\\Seen", true).unwrap();
            store.queue_delete(&[first.id]).unwrap();
        }
    }
    assert!(broken > 20, "only {broken} syncs were cut");

    proxy.cut_after.store(usize::MAX, Ordering::SeqCst);
    for _ in 0..2 {
        let report = full_sync(&mut store, &account).await.unwrap();
        assert!(report.failed_folders.is_empty(), "{report:?}");
    }
    assert!(!store.has_pending_ops().unwrap());
    let inbox = server.uids("INBOX", "ALL").await;
    let trash = server.uids("Trash", "ALL").await;
    assert_eq!(local_uids(&store, folder(&store, &account, "INBOX")), inbox);
    assert_eq!(local_uids(&store, folder(&store, &account, "Trash")), trash);
    assert!(!trash.is_empty());
    // COPY plus delete may leave a second copy when cut in between; a mail
    // must never be missing.
    let mut subjects = BTreeSet::new();
    for path in ["INBOX", "Trash"] {
        let mails = store
            .folder_messages(folder(&store, &account, path), 1000)
            .unwrap();
        subjects.extend(mails.into_iter().filter_map(|m| m.header.subject));
    }
    assert_eq!(subjects.len(), 40, "{subjects:?}");
}

#[tokio::test]
async fn cut_connections_lose_nothing() {
    survives_cuts(FULL).await;
}

#[tokio::test]
async fn cut_connections_lose_nothing_on_a_basic_server() {
    survives_cuts(BASIC).await;
}

#[tokio::test]
async fn a_refused_deletion_brings_the_mail_back() {
    let server = dovecot!(FULL);
    server
        .append("INBOX", ["bleibt".into(), "weg".into()])
        .await;
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, server.port, None);
    full_sync(&mut store, &account).await.unwrap();
    let inbox = folder(&store, &account, "INBOX");

    // Halcyon believes in a trash folder the server does not have.
    let mut other = server.session().await;
    store
        .upsert_folder(account.id, "Alt", None, Some(FolderRole::Trash), true)
        .unwrap();
    store
        .upsert_folder(account.id, "Trash", None, None, true)
        .unwrap();
    store
        .queue_delete(&[local_id(&store, inbox, "weg")])
        .unwrap();
    assert_eq!(local_uids(&store, inbox).len(), 1);

    let caps = imap::probe(&account.imap, &password()).await.unwrap();
    let mut refused = 0;
    for _ in 0..5 {
        refused += sync::flush_changes(&mut store, &mut other, &caps, account.id)
            .await
            .unwrap()
            .refused;
    }
    assert_eq!(refused, 1);
    let report = full_sync(&mut store, &account).await.unwrap();
    assert_eq!(report.new_messages, 1);
    assert_eq!(
        local_uids(&store, folder(&store, &account, "INBOX")).len(),
        2
    );
}

#[tokio::test]
async fn a_renumbered_folder_does_not_lose_the_wrong_mail() {
    let server = dovecot!(FULL);
    server
        .append("Projekt", ["alt1".into(), "alt2".into()])
        .await;
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, server.port, None);
    full_sync(&mut store, &account).await.unwrap();
    let projekt = folder(&store, &account, "Projekt");
    store
        .queue_delete(&[local_id(&store, projekt, "alt1")])
        .unwrap();

    // Same name, new folder: UID 1 is a different mail now.
    let mut s = server.session().await;
    s.delete("Projekt").await.unwrap();
    // UIDVALIDITY counts in seconds.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    s.create("Projekt").await.unwrap();
    server
        .append("Projekt", ["neu1".into(), "neu2".into()])
        .await;

    let report = full_sync(&mut store, &account).await.unwrap();
    assert_eq!(report.changes_refused, 1);
    assert_eq!(server.uids("Projekt", "ALL").await.len(), 2);
    assert!(server.uids("Trash", "ALL").await.is_empty());
    let projekt = folder(&store, &account, "Projekt");
    local_id(&store, projekt, "neu1");
    local_id(&store, projekt, "neu2");
}

#[tokio::test]
async fn mails_marked_deleted_elsewhere_survive_on_a_basic_server() {
    let server = dovecot!(BASIC);
    server
        .append("INBOX", (1..=3).map(|i| format!("mail{i}")))
        .await;
    let mut s = server.session().await;
    s.select("INBOX").await.unwrap();
    // Another program marked mail 1 but did not remove it.
    {
        use futures::TryStreamExt;
        let _: Vec<_> = s
            .uid_store("1", "+FLAGS (\\Deleted)")
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
    }
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, server.port, None);
    full_sync(&mut store, &account).await.unwrap();
    let inbox = folder(&store, &account, "INBOX");
    store
        .queue_delete(&[local_id(&store, inbox, "mail2")])
        .unwrap();
    full_sync(&mut store, &account).await.unwrap();

    assert_eq!(server.uids("INBOX", "ALL").await, BTreeSet::from([1, 3]));
    assert_eq!(server.uids("INBOX", "DELETED").await, BTreeSet::from([1]));
    assert_eq!(server.uids("Trash", "ALL").await.len(), 1);
}

#[tokio::test]
async fn a_silent_connection_is_given_up() {
    let server = dovecot!(FULL);
    let proxy = Proxy::start(server.port).await;
    let (session, _) = imap::login(&config_for(proxy.port), &password())
        .await
        .unwrap();
    let (mut busy, _) = imap::login(&config_for(proxy.port), &password())
        .await
        .unwrap();
    let mut idle = session;
    idle.select("INBOX").await.unwrap();
    proxy.silent.store(true, Ordering::SeqCst);
    // From here only timers can move things on; paused time jumps to them.
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    assert!(busy.select("INBOX").await.is_err());
    assert!(start.elapsed() < Duration::from_secs(200));
    let start = tokio::time::Instant::now();
    assert!(
        sync::idle_wait(idle, Duration::from_secs(120))
            .await
            .is_err()
    );
    assert!(start.elapsed() < Duration::from_secs(200));
}

// ----- sending ---------------------------------------------------------------

#[tokio::test]
async fn a_mail_is_sent_once_and_its_copy_filed_later() {
    let server = dovecot!(FULL);
    let proxy = Proxy::start(server.port).await;
    let smtp = SmtpServer::start().await;
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, proxy.port, Some(smtp.port));
    full_sync(&mut store, &account).await.unwrap();
    let t = unix_now();
    queue_mail(&store, &account, t);

    // Delivery works, but the mailbox is out of reach.
    proxy.cut_after.store(1, Ordering::SeqCst);
    let events = run_outbox(&mut store, t).await;
    assert!(events.iter().any(|e| matches!(e, OutboxEvent::Sent { .. })));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, OutboxEvent::SentCopyDelayed { .. }))
    );
    assert_eq!(state(&store), ["copy_due"]);
    // The computer's name is nobody's business.
    assert_eq!(smtp.greetings.lock().unwrap()[0], "EHLO [127.0.0.1]");
    // Even after a restart it is not sent again.
    store.requeue_interrupted_outgoing().unwrap();

    proxy.cut_after.store(usize::MAX, Ordering::SeqCst);
    run_outbox(&mut store, t + 30).await;
    assert!(state(&store).is_empty());
    assert_eq!(smtp.received.lock().unwrap().len(), 1);
    assert_eq!(server.uids("Sent", "ALL").await.len(), 1);
}

#[tokio::test]
async fn a_copy_that_got_through_unnoticed_is_not_filed_twice() {
    let server = dovecot!(FULL);
    let smtp = SmtpServer::start().await;
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, server.port, Some(smtp.port));
    full_sync(&mut store, &account).await.unwrap();
    let t = unix_now();
    queue_mail(&store, &account, t);
    outbox::step(&mut store, &Fixed, t, |_| {}).await.unwrap();
    // Halcyon ended right after the copy was stored, before noting it.
    let item = store.claim_due_copy(t).unwrap().unwrap();
    send::file_sent_copy(
        &account,
        &password(),
        "Sent",
        &item.built.message_id,
        &item.built.record,
    )
    .await
    .unwrap();
    store.requeue_interrupted_outgoing().unwrap();
    run_outbox(&mut store, t).await;
    assert!(state(&store).is_empty());
    assert_eq!(server.uids("Sent", "ALL").await.len(), 1);
}

#[tokio::test]
async fn an_unreachable_server_is_tried_for_days_a_refusal_is_final() {
    // No IMAP server needed: nothing is delivered until the end.
    let smtp = SmtpServer::start().await;
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, 1, Some(smtp.port));
    *smtp.mode.lock().unwrap() = Smtp::RejectForNow;
    let mut t = unix_now();
    let id = queue_mail(&store, &account, t);
    // A whole day without success.
    for _ in 0..90 {
        run_outbox(&mut store, t).await;
        assert_eq!(state(&store), ["queued"]);
        t = store.next_outgoing_due().unwrap().unwrap();
    }
    assert!(t - unix_now() > 20 * 3600);
    // The network is back: no waiting for the next turn.
    store.retry_waiting_outgoing(t - 600).unwrap();
    *smtp.mode.lock().unwrap() = Smtp::RejectForever;
    let events = run_outbox(&mut store, t - 600).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, OutboxEvent::Failed { .. }))
    );
    assert_eq!(state(&store), ["failed"]);

    // It stays until the user decides, and can still be sent.
    *smtp.mode.lock().unwrap() = Smtp::Accept;
    store.retry_outgoing(id, t).unwrap();
    outbox::step(&mut store, &Fixed, t, |_| {}).await.unwrap();
    assert_eq!(smtp.received.lock().unwrap().len(), 1);
}

/// A draft with a file goes to the server and comes back whole on a computer
/// that has never seen it.
#[tokio::test(flavor = "multi_thread")]
async fn a_draft_travels_with_its_attachment() {
    let server = dovecot!(FULL);
    let mut store = Store::open_in_memory().unwrap();
    let account = add_account(&store, server.port, None);
    full_sync(&mut store, &account).await.unwrap();
    let data: Vec<u8> = (0..=255).cycle().take(3_000_000).collect();
    let file = store
        .add_draft_file("Übersicht.pdf", "application/pdf", &data, 1)
        .unwrap();
    let draft = Draft {
        account_id: account.id,
        subject: "Mit Datei".into(),
        body: "Anbei".into(),
        attachments: vec![file],
        ..Default::default()
    };
    let files = store.outgoing_files(&draft.attachments).unwrap();
    let folder_path = store.drafts_folder(account.id).unwrap().unwrap();
    halcyon_core::drafts::upload(&account, &password(), &folder_path, &draft, &files)
        .await
        .unwrap();

    let mut other = Store::open_in_memory().unwrap();
    let account = add_account(&other, server.port, None);
    full_sync(&mut other, &account).await.unwrap();
    let drafts = folder(&other, &account, &folder_path);
    let id = local_id(&other, drafts, "Mit Datei");
    let uid = other.message(id).unwrap().unwrap().header.uid;
    let raw = sync::download_message(&account, &password(), &folder_path, uid)
        .await
        .unwrap();
    let back = other.adopt_server_draft(id, &raw, 1).unwrap().draft;
    assert_eq!(back.body.trim(), "Anbei");
    let files = other.outgoing_files(&back.attachments).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "Übersicht.pdf");
    assert!(files[0].data == data);
}
