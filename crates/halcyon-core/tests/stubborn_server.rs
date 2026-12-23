//! Sync against a scripted IMAP server that refuses what a healthy one would
//! not: Dovecot cannot be talked into a damaged message or a search that
//! fails.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use halcyon_core::imap::{self, Credentials};
use halcyon_core::model::{Account, AuthMethod, FolderRole, Security, ServerConfig};
use halcyon_core::store::Store;
use halcyon_core::{Error, sync};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct Script {
    /// UID and subject of the mails in the only folder, the inbox.
    mails: BTreeMap<u32, &'static str>,
    /// Mails the server cannot read.
    damaged: BTreeSet<u32>,
    /// Commands (as they start) that are answered with NO.
    refuse: Vec<&'static str>,
    /// UIDs marked as deleted.
    deleted: BTreeSet<u32>,
    /// Messages copied so far.
    copies: usize,
    /// Answer to LOGIN instead of OK; empty cuts the connection.
    login: Option<&'static str>,
    /// Arrives between DONE and the end of IDLE.
    after_done: Option<(u32, &'static str)>,
}

struct Server {
    port: u16,
    script: Arc<Mutex<Script>>,
}

impl Server {
    async fn start(mails: &[(u32, &'static str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Server {
            port: listener.local_addr().unwrap().port(),
            script: Arc::new(Mutex::new(Script {
                mails: mails.iter().copied().collect(),
                ..Script::default()
            })),
        };
        let script = server.script.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, script.clone()));
            }
        });
        server
    }

    fn change(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.lock().unwrap());
    }

    fn config(&self) -> ServerConfig {
        ServerConfig {
            host: "127.0.0.1".into(),
            port: self.port,
            security: Security::Plain,
            username: "max".into(),
            auth: AuthMethod::Password,
        }
    }

    fn account(&self, store: &Store) -> Account {
        store
            .add_account(&Account {
                id: 0,
                email: "max@example.org".into(),
                display_name: None,
                imap: self.config(),
                smtp: None,
            })
            .unwrap()
    }
}

fn password() -> Credentials {
    Credentials::Password("geheim".into())
}

async fn serve(stream: TcpStream, script: Arc<Mutex<Script>>) -> Option<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"* OK bereit\r\n").await.ok()?;
    while let Some(line) = lines.next_line().await.ok()? {
        let (tag, command) = line.split_once(' ')?;
        if command == "IDLE" {
            write.write_all(b"+ idling\r\n").await.ok()?;
            assert_eq!(lines.next_line().await.ok()??, "DONE");
            let late = {
                let mut s = script.lock().unwrap();
                let late = s.after_done.take();
                s.mails.extend(late);
                late.map(|_| format!("* {} EXISTS\r\n", s.mails.len()))
            };
            let answer = format!("{}{tag} OK\r\n", late.unwrap_or_default());
            write.write_all(answer.as_bytes()).await.ok()?;
            continue;
        }
        let answer = script.lock().unwrap().answer(command)?;
        let (untagged, end) = answer;
        let answer = format!("{untagged}{tag} {end}\r\n");
        write.write_all(answer.as_bytes()).await.ok()?;
    }
    Some(())
}

impl Script {
    /// Untagged responses and the final status; `None` hangs up.
    fn answer(&mut self, command: &str) -> Option<(String, String)> {
        let ok = |text: String| Some((text, "OK fertig".to_string()));
        let no = |text: String| Some((text, "NO geht nicht".to_string()));
        if self.refuse.iter().any(|c| command.starts_with(c)) {
            return no(String::new());
        }
        let words: Vec<&str> = command.split(' ').collect();
        match words[..] {
            ["LOGIN", ..] => match self.login {
                None => ok(String::new()),
                Some("") => None,
                Some(refusal) => Some((String::new(), refusal.to_string())),
            },
            ["CAPABILITY", ..] => ok("* CAPABILITY IMAP4rev1 IDLE\r\n".into()),
            ["LIST", ..] => ok("* LIST () \"/\" INBOX\r\n".into()),
            ["SELECT" | "EXAMINE", ..] => ok(format!(
                "* {} EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT {}] ok\r\n",
                self.mails.len(),
                self.mails.keys().max().unwrap_or(&0) + 1,
            )),
            ["UID", "SEARCH", ref query @ ..] => {
                let found: Vec<String> = self
                    .mails
                    .keys()
                    .filter(|uid| match query {
                        ["ALL"] => true,
                        ["UID", set] => in_set(set, **uid),
                        ["DELETED", "NOT", "UID", set] => {
                            self.deleted.contains(uid) && !in_set(set, **uid)
                        }
                        _ => panic!("unexpected search: {command}"),
                    })
                    .map(u32::to_string)
                    .collect();
                ok(format!("* SEARCH {}\r\n", found.join(" ")))
            }
            ["UID", "FETCH", set, ..] => {
                let mut text = String::new();
                for (uid, subject) in self.mails.iter().filter(|(uid, _)| in_set(set, **uid)) {
                    let header = format!("Subject: {subject}\r\n\r\n");
                    let wants_content = command.contains("BODY.PEEK");
                    if wants_content && self.damaged.contains(uid) {
                        // Like many servers: ends at the first damaged mail.
                        return no(text);
                    }
                    text += &if command.contains("HEADER.FIELDS") {
                        format!(
                            "* 1 FETCH (UID {uid} FLAGS () RFC822.SIZE 100 INTERNALDATE \
                             \"{}\" BODY[HEADER.FIELDS (SUBJECT)] {{{}}}\r\n{header})\r\n",
                            chrono::Utc::now().format("%d-%b-%Y %H:%M:%S +0000"),
                            header.len(),
                        )
                    } else if wants_content {
                        format!(
                            "* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n{header})\r\n",
                            header.len()
                        )
                    } else {
                        format!("* 1 FETCH (UID {uid} FLAGS (\\Seen))\r\n")
                    };
                }
                ok(text)
            }
            ["UID", "STORE", set, sign, _] => {
                for uid in self.mails.keys().filter(|uid| in_set(set, **uid)) {
                    if sign.starts_with('+') {
                        self.deleted.insert(*uid);
                    } else {
                        self.deleted.remove(uid);
                    }
                }
                ok(String::new())
            }
            ["UID", "COPY", ..] => {
                self.copies += 1;
                ok(String::new())
            }
            ["NOOP" | "LOGOUT"] => ok(String::new()),
            _ => panic!("unexpected command: {command}"),
        }
    }
}

fn in_set(set: &str, uid: u32) -> bool {
    set.split(',').any(|part| match part.split_once(':') {
        Some((from, "*")) => uid >= from.parse().unwrap(),
        Some((from, to)) => (from.parse().unwrap()..=to.parse().unwrap()).contains(&uid),
        None => part.parse() == Ok(uid),
    })
}

/// UID and whether the content is there.
fn local(store: &Store, account: &Account) -> Vec<(u32, bool)> {
    let mut mails: Vec<(u32, bool)> = store
        .messages(Some(account.id), Some(FolderRole::Inbox), 100)
        .unwrap()
        .iter()
        .map(|m| (m.header.uid, store.body(m.id).unwrap().is_some()))
        .collect();
    mails.sort_unstable();
    mails
}

async fn full_sync(store: &mut Store, account: &Account) -> sync::SyncReport {
    sync::sync_account(store, account, &password(), |_| {})
        .await
        .unwrap()
}

#[tokio::test]
async fn a_damaged_mail_does_not_hide_the_others() {
    let server = Server::start(&[(1, "eins"), (2, "kaputt"), (3, "drei")]).await;
    server.change(|s| {
        s.damaged.insert(2);
    });
    let mut store = Store::open_in_memory().unwrap();
    let account = server.account(&store);

    let report = full_sync(&mut store, &account).await;
    assert!(report.failed_folders.is_empty());
    assert_eq!(report.new_messages, 2);
    assert_eq!(local(&store, &account), [(1, true), (3, true)]);

    // New mail still comes in over the live connection, every time.
    let (mut session, caps) = imap::login(&account.imap, &password()).await.unwrap();
    for uid in [4, 5] {
        server.change(|s| {
            s.mails.insert(uid, "neu");
        });
        let report = sync::sync_inbox(&mut store, &mut session, &caps, &account)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.new_messages, 1);
    }

    // The server recovered: the mail turns up.
    server.change(|s| s.damaged.clear());
    full_sync(&mut store, &account).await;
    assert_eq!(
        local(&store, &account),
        [(1, true), (2, true), (3, true), (4, true), (5, true)]
    );
}

#[tokio::test]
async fn a_failed_search_or_listing_deletes_nothing() {
    let server = Server::start(&[(1, "eins"), (2, "zwei")]).await;
    let mut store = Store::open_in_memory().unwrap();
    let account = server.account(&store);
    full_sync(&mut store, &account).await;
    assert_eq!(local(&store, &account).len(), 2);

    server.change(|s| s.refuse = vec!["UID SEARCH"]);
    let report = full_sync(&mut store, &account).await;
    assert_eq!(report.failed_folders.len(), 1);
    assert_eq!(local(&store, &account).len(), 2);

    server.change(|s| s.refuse = vec!["LIST"]);
    assert!(
        sync::sync_account(&mut store, &account, &password(), |_| {})
            .await
            .is_err()
    );
    assert_eq!(local(&store, &account).len(), 2);
}

#[tokio::test]
async fn refused_flags_do_not_hold_up_new_mail() {
    let server = Server::start(&[(1, "eins")]).await;
    let mut store = Store::open_in_memory().unwrap();
    let account = server.account(&store);
    full_sync(&mut store, &account).await;
    server.change(|s| {
        s.refuse = vec!["UID FETCH 1:1 (UID FLAGS)"];
        s.mails.insert(2, "zwei");
    });
    assert_eq!(full_sync(&mut store, &account).await.new_messages, 1);
}

#[tokio::test]
async fn a_refused_deletion_is_noticed_and_spares_other_marks() {
    let server = Server::start(&[(1, "eins"), (2, "zwei")]).await;
    let mut store = Store::open_in_memory().unwrap();
    let account = server.account(&store);
    full_sync(&mut store, &account).await;
    // Another program marked mail 1.
    server.change(|s| {
        s.deleted.insert(1);
        s.refuse = vec!["EXPUNGE"];
    });
    let doomed = store
        .messages(Some(account.id), Some(FolderRole::Inbox), 10)
        .unwrap()
        .into_iter()
        .find(|m| m.header.uid == 2)
        .unwrap();
    store
        .upsert_folder(account.id, "Trash", None, Some(FolderRole::Trash), true)
        .unwrap();
    store.queue_delete(&[doomed.id]).unwrap();

    let (mut session, caps) = imap::login(&account.imap, &password()).await.unwrap();
    let mut refused = 0;
    for _ in 0..5 {
        let done = sync::flush_changes(&mut store, &mut session, &caps, account.id)
            .await
            .unwrap();
        assert_eq!(done.sent, 0);
        refused += done.refused;
    }
    assert_eq!(refused, 1);
    let script = server.script.lock().unwrap();
    assert!(script.deleted.contains(&1));
    assert_eq!(script.copies, 1);
}

#[tokio::test]
async fn only_a_refused_password_counts_as_one() {
    let server = Server::start(&[]).await;
    let mut results = Vec::new();
    for answer in [
        "NO [AUTHENTICATIONFAILED] Invalid credentials",
        "NO Login failed",
        "NO [UNAVAILABLE] Temporary authentication failure",
        "",
    ] {
        server.change(|s| s.login = Some(answer));
        let error = imap::login(&server.config(), &password())
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("geheim"));
        results.push(matches!(error, Error::Auth(_)));
    }
    assert_eq!(results, [true, true, false, false]);
}

#[tokio::test]
async fn mail_that_arrives_between_two_looks_is_noticed() {
    let server = Server::start(&[(1, "eins")]).await;
    let mut store = Store::open_in_memory().unwrap();
    let account = server.account(&store);
    full_sync(&mut store, &account).await;
    let (mut session, caps) = imap::login(&account.imap, &password()).await.unwrap();
    let seen = sync::sync_inbox(&mut store, &mut session, &caps, &account)
        .await
        .unwrap()
        .unwrap()
        .seen;

    // While other folders were checked.
    let quiet = sync::return_to_inbox(&mut session, "INBOX", seen).await;
    assert!(!quiet.unwrap());
    server.change(|s| {
        s.mails.insert(2, "zwei");
    });
    let news = sync::return_to_inbox(&mut session, "INBOX", seen).await;
    assert!(news.unwrap());

    // Just as the wait ended.
    let short = Duration::from_millis(50);
    let (session, news) = sync::idle_wait(session, short).await.unwrap();
    assert!(!news);
    server.change(|s| s.after_done = Some((3, "drei")));
    let (_, news) = sync::idle_wait(session, short).await.unwrap();
    assert!(news);
}
