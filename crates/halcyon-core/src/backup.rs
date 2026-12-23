//! Backups of what exists nowhere else.
//!
//! Mail comes back from the server, but assignments, learned behaviour,
//! invoice proofs, drafts and the outbox live only in the local database. A
//! backup holds everything except the downloaded mail contents, encrypted
//! with the database's own key. With that key written down (the "recovery
//! key") a backup also opens on another computer or after the keychain was
//! lost.

use std::path::{Path, PathBuf};

use rusqlite::params;
use serde::Serialize;

use crate::dbkey::{self, DbKey, FileState};
use crate::store::Store;
use crate::{Error, Result};

/// Backups kept; older ones are removed.
const KEEP: usize = 5;
const PREFIX: &str = "halcyon-";
const SUFFIX: &str = ".backup.db";

#[derive(Clone, Debug, Serialize)]
pub struct BackupInfo {
    pub name: String,
    /// Unix seconds.
    pub created_at: i64,
    pub size: u64,
}

/// The folder next to the database that holds its backups.
pub fn dir_for(db: &Path) -> PathBuf {
    db.with_file_name("backups")
}

/// Existing backups, newest first.
pub fn list(db: &Path) -> Result<Vec<BackupInfo>> {
    let entries = match std::fs::read_dir(dir_for(db)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // The time is part of the name: copying files changes their dates.
        let created_at = name
            .strip_prefix(PREFIX)
            .and_then(|n| n.strip_suffix(SUFFIX))
            .and_then(|n| n.parse().ok());
        if let Some(created_at) = created_at {
            found.push(BackupInfo {
                name,
                created_at,
                size: entry.metadata()?.len(),
            });
        }
    }
    found.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    Ok(found)
}

/// Writes a new backup and removes the oldest ones. A backup only counts once
/// it is complete and checked, so a crash or a damaged database never costs
/// an older one.
pub fn create(db: &Path, key: &DbKey, now: i64) -> Result<BackupInfo> {
    let dir = dir_for(db);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(".unfinished.db");
    dbkey::remove_with_journal(&tmp)?;
    copy_into(db, &tmp, key)?;

    let name = format!("{PREFIX}{now}{SUFFIX}");
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(&tmp, dir.join(&name))?;
    dbkey::remove_with_journal(&tmp)?;
    for old in list(db)?.into_iter().skip(KEEP) {
        std::fs::remove_file(dir.join(&old.name))?;
    }
    let size = std::fs::metadata(dir.join(&name))?.len();
    Ok(BackupInfo {
        name,
        created_at: now,
        size,
    })
}

fn copy_into(db: &Path, target: &Path, key: &DbKey) -> Result<()> {
    // Opening the original first brings both to the same schema.
    drop(Store::open_with_key(db, key)?);
    let store = Store::open_with_key(target, key)?;
    let conn = &store.conn;
    conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    conn.execute(
        "ATTACH DATABASE ?1 AS source KEY ?2",
        params![db.to_string_lossy(), key.pragma_value()],
    )?;
    // One transaction: the copy shows a single moment.
    let tx = conn.unchecked_transaction()?;
    let tables: Vec<String> = tx
        .prepare(
            "SELECT name FROM main.sqlite_master
             WHERE type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL%'
               AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'messages_fts%'
               AND name <> 'message_bodies'
             ORDER BY rowid",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for table in tables {
        let columns: Vec<String> = tx
            .prepare("SELECT '\"' || name || '\"' FROM pragma_table_info(?1)")?
            .query_map([&table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let columns = columns.join(", ");
        // The fresh schema comes with default rows (the bundles).
        tx.execute_batch(&format!(
            "DELETE FROM main.\"{table}\";
             INSERT INTO main.\"{table}\" ({columns})
                SELECT {columns} FROM source.\"{table}\";"
        ))?;
    }
    tx.commit()?;
    conn.execute_batch("DETACH DATABASE source; PRAGMA journal_mode = DELETE;")?;
    let ok: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if ok != "ok" {
        return Err(Error::Other(format!("backup is damaged: {ok}")));
    }
    Ok(())
}

/// Puts a backup in the database's place. The current file is kept under
/// another name, whatever state it is in. Must not run while the database is
/// in use.
pub fn restore(db: &Path, key: &DbKey, name: &str, now: i64) -> Result<()> {
    let info = list(db)?
        .into_iter()
        .find(|b| b.name == name)
        .ok_or_else(|| Error::Other("Diese Sicherung gibt es nicht.".into()))?;
    let tmp = db.with_file_name(".restoring.db");
    dbkey::remove_with_journal(&tmp)?;
    std::fs::copy(dir_for(db).join(&info.name), &tmp)?;
    {
        let store = Store::open_with_key(&tmp, key)?;
        store.conn.execute_batch(&format!(
            // Since the backup, waiting mail may have been sent and changes
            // may have reached the server. Repeating them blindly could send
            // a mail twice, so the user decides about the mail and the server
            // about the rest.
            "UPDATE outbox SET state = 'failed',
                last_error = 'Stammt aus einer Sicherung. Bitte unter „Gesendet“ prüfen, ob die Mail schon verschickt wurde.'
             WHERE state IN ('queued', 'sending');
             UPDATE outbox SET state = 'copy_due', send_after = {now} WHERE state = 'copying';
             DELETE FROM pending_ops;
             UPDATE folders SET highest_modseq = NULL;
             PRAGMA wal_checkpoint(TRUNCATE);"
        ))?;
    }
    if dbkey::file_state(db)? != FileState::Missing {
        for suffix in ["", "-wal", "-shm"] {
            let from = dbkey::with_suffix(db, suffix);
            if from.exists() {
                let to = dbkey::with_suffix(db, &format!(".replaced-{now}{suffix}"));
                std::fs::rename(from, to)?;
            }
        }
    }
    std::fs::rename(&tmp, db)?;
    dbkey::remove_with_journal(&tmp)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send::{Draft, build};
    use crate::store::tests::{account, header};

    fn filled(path: &Path, key: &DbKey) -> Store {
        let mut store = Store::open_with_key(path, key).unwrap();
        let a = store.add_account(&account("a@example.org")).unwrap();
        let f = store
            .upsert_folder(a.id, "INBOX", None, None, true)
            .unwrap();
        store
            .insert_messages(f.id, &[header(1, "Rechnung", "x@example.org", 1)])
            .unwrap();
        let id = store.messages(None, None, 1).unwrap()[0].id;
        store
            .store_body(id, b"Subject: Rechnung\r\n\r\nInhalt")
            .unwrap();
        store.queue_flag(&[id], "\\Seen", true).unwrap();
        store.create_bundle("Verein").unwrap();
        let draft = Draft {
            account_id: a.id,
            to: vec![crate::reply::Recipient {
                name: None,
                address: "b@example.org".into(),
            }],
            subject: "Hallo".into(),
            ..Default::default()
        };
        let built = build(&draft, &[], &a, std::time::SystemTime::now()).unwrap();
        store.queue_outgoing(&draft, &built, 100).unwrap();
        store
    }

    #[test]
    fn a_backup_brings_everything_but_mail_contents_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        let key = DbKey::generate().unwrap();
        let store = filled(&path, &key);
        let info = create(&path, &key, 1000).unwrap();
        drop(store);
        // Encrypted like the original.
        let file = dir_for(&path).join(&info.name);
        assert_eq!(dbkey::file_state(&file).unwrap(), FileState::Encrypted);

        std::fs::write(&path, b"broken broken broken").unwrap();
        assert!(Store::open_with_key(&path, &key).is_err());
        restore(&path, &key, &info.name, 2000).unwrap();

        let store = Store::open_with_key(&path, &key).unwrap();
        assert!(store.bundles().unwrap().iter().any(|b| b.name == "Verein"));
        let found = store.search("Rechnung", 5).unwrap();
        assert_eq!(found.len(), 1);
        assert!(store.body(found[0].id).unwrap().is_none());
        // Nothing is sent or changed on the server without asking.
        assert_eq!(store.outbox().unwrap()[0].state, "failed");
        assert!(!store.has_pending_ops().unwrap());
        // The broken file is still there.
        assert!(dir.path().join("h.db.replaced-2000").exists());
    }

    #[test]
    fn old_backups_go_and_a_damaged_database_costs_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        let key = DbKey::generate().unwrap();
        drop(filled(&path, &key));
        for t in 1..=7 {
            create(&path, &key, t).unwrap();
        }
        let times =
            |p: &Path| -> Vec<i64> { list(p).unwrap().iter().map(|b| b.created_at).collect() };
        assert_eq!(times(&path), [7, 6, 5, 4, 3]);
        std::fs::write(&path, b"broken broken broken").unwrap();
        assert!(create(&path, &key, 8).is_err());
        assert_eq!(times(&path), [7, 6, 5, 4, 3]);
        assert!(restore(&path, &key, "../h.db", 9).is_err());
    }
}
