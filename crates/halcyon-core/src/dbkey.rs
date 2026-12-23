//! Encryption of the local database (SQLCipher).
//!
//! The database holds every mail Halcyon has seen, so a copied disk or a
//! backup must not expose it. Each database file gets its own random
//! 256-bit key, kept in the system keychain next to the account passwords
//! ([`crate::secrets`]); the file itself never contains it. Because the key
//! is random, SQLCipher's password stretching is skipped (raw key), which
//! keeps opening a connection fast.
//!
//! A database from before encryption is converted once, the first time it
//! is opened: copied into an encrypted file with `sqlcipher_export`, checked,
//! and then moved over the old file. Blocks the old file used may stay on
//! the disk until they are overwritten; that cannot be helped from here.
//!
//! If the key is lost (a fresh keychain), the encrypted file cannot be read
//! any more. Mail itself is still on the server; Halcyon says so and the
//! user can start over with a new database.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rusqlite::Connection;

use crate::{Error, Result, secrets};

/// The first bytes of every unencrypted SQLite file.
const PLAIN_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// A database key: 32 random bytes, as 64 hex digits.
#[derive(Clone)]
pub struct DbKey(String);

impl std::fmt::Debug for DbKey {
    // Keys must never reach a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DbKey(…)")
    }
}

impl DbKey {
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| Error::Other(format!("no random source: {e}")))?;
        Ok(DbKey(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }

    /// Accepts only what [`DbKey::generate`] produces.
    pub fn from_hex(hex: &str) -> Option<Self> {
        (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| DbKey(hex.to_ascii_lowercase()))
    }

    pub fn hex(&self) -> &str {
        &self.0
    }

    /// The value for `PRAGMA key` / `ATTACH … KEY`: a raw key, no stretching.
    pub(crate) fn pragma_value(&self) -> String {
        format!("x'{}'", self.0)
    }
}

/// What is in a database file.
#[derive(Debug, PartialEq, Eq)]
pub enum FileState {
    Missing,
    /// An unencrypted SQLite file (from before encryption).
    Plain,
    /// Anything else: an encrypted database (or a broken file).
    Encrypted,
}

pub fn file_state(path: &Path) -> Result<FileState> {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FileState::Missing),
        Err(e) => return Err(e.into()),
    };
    let mut head = [0u8; 16];
    match file.read_exact(&mut head) {
        // An empty file is what SQLite leaves after creating and not writing.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(FileState::Missing),
        Err(e) => Err(e.into()),
        Ok(()) if &head == PLAIN_HEADER => Ok(FileState::Plain),
        Ok(()) => Ok(FileState::Encrypted),
    }
}

/// Unlocks a fresh connection and checks that the key fits.
pub(crate) fn unlock(conn: &Connection, key: &DbKey) -> Result<()> {
    conn.pragma_update(None, "key", key.pragma_value())?;
    // The key is only checked on first access.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(|_| {
        Error::Other(
            "Die Datenbank lässt sich mit dem gespeicherten Schlüssel nicht öffnen.".into(),
        )
    })?;
    Ok(())
}

/// Converts an unencrypted database file into an encrypted one in place.
pub fn encrypt_in_place(path: &Path, key: &DbKey) -> Result<()> {
    let tmp = sibling(path, "encrypting");
    remove_with_journal(&tmp)?;
    {
        let plain = Connection::open(path)?;
        // Everything from the write-ahead log into the main file first.
        plain.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        let version: i64 = plain.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        plain.execute(
            "ATTACH DATABASE ?1 AS encrypted KEY ?2",
            rusqlite::params![tmp.to_string_lossy(), key.pragma_value()],
        )?;
        plain.query_row("SELECT sqlcipher_export('encrypted')", [], |_| Ok(()))?;
        // sqlcipher_export copies tables, not the schema version.
        plain.execute_batch(&format!("PRAGMA encrypted.user_version = {version};"))?;
        plain.execute("DETACH DATABASE encrypted", [])?;
    }
    // Check the copy before the original goes.
    {
        let copy = Connection::open(&tmp)?;
        unlock(&copy, key)?;
        let ok: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if ok != "ok" {
            return Err(Error::Other(format!("encrypted copy is damaged: {ok}")));
        }
    }
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(with_suffix(path, suffix));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn sibling(path: &Path, tag: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "halcyon.db".into());
    path.with_file_name(format!(".{name}.{tag}"))
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

pub(crate) fn remove_with_journal(path: &Path) -> Result<()> {
    for p in [
        path.to_path_buf(),
        with_suffix(path, "-wal"),
        with_suffix(path, "-shm"),
        with_suffix(path, "-journal"),
    ] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The key for a database file, from the keychain; created (and the file
/// converted) on first use. Cached per process: the keychain is slow, and
/// the app opens several connections.
pub fn key_for(path: &Path) -> Result<DbKey> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, DbKey>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut cache = cache
        .lock()
        .map_err(|_| Error::Other("key cache poisoned".into()))?;
    let id = keychain_id(path);
    if let Some(key) = cache.get(&id) {
        return Ok(key.clone());
    }

    let stored = secrets::load_database_key(&id.to_string_lossy())?;
    let state = file_state(path)?;
    let key = match (stored.and_then(|h| DbKey::from_hex(&h)), state) {
        (Some(key), FileState::Plain) => {
            encrypt_in_place(path, &key)?;
            key
        }
        (Some(key), _) => key,
        (None, FileState::Encrypted) => {
            return Err(Error::Secret(
                "Der Schlüssel der Datenbank fehlt im Schlüsselbund. Ohne ihn lässt sie sich \
                 nicht lesen; die Mails liegen aber weiter auf dem Server."
                    .into(),
            ));
        }
        (None, state) => {
            let key = DbKey::generate()?;
            secrets::store_database_key(&id.to_string_lossy(), key.hex())?;
            // Only continue once the keychain really has it: a key that is
            // not stored would lock the data away for good.
            let back = secrets::load_database_key(&id.to_string_lossy())?;
            if back.as_deref() != Some(key.hex()) {
                return Err(Error::Secret(
                    "the keychain did not keep the database key".into(),
                ));
            }
            if state == FileState::Plain {
                encrypt_in_place(path, &key)?;
            }
            key
        }
    };
    cache.insert(id, key.clone());
    Ok(key)
}

/// The key as the user writes it down: groups of eight.
pub fn recovery_key(key: &DbKey) -> String {
    key.hex()
        .as_bytes()
        .chunks(8)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Puts a written-down key back into the keychain. It has to open the
/// database or, if there is none, its newest backup.
pub fn adopt_recovery_key(path: &Path, typed: &str) -> Result<DbKey> {
    let hex: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let key = DbKey::from_hex(&hex).ok_or_else(|| {
        Error::Other("Der Schlüssel besteht aus 64 Zeichen von 0 bis 9 und a bis f.".into())
    })?;
    let mut candidates = vec![path.to_path_buf()];
    let dir = crate::backup::dir_for(path);
    candidates.extend(crate::backup::list(path)?.iter().map(|b| dir.join(&b.name)));
    let fits = candidates.iter().any(|p| {
        file_state(p).is_ok_and(|s| s == FileState::Encrypted)
            && Connection::open(p).is_ok_and(|c| unlock(&c, &key).is_ok())
    });
    if !fits {
        return Err(Error::Other(
            "Der Schlüssel passt weder zur Datenbank noch zu einer Sicherung.".into(),
        ));
    }
    secrets::store_database_key(&keychain_id(path).to_string_lossy(), key.hex())?;
    Ok(key)
}

/// One keychain entry per database file, named by its absolute path.
fn keychain_id(path: &Path) -> PathBuf {
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(dir) = parent.canonicalize() {
            return dir.join(name);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn keys_are_random_and_never_printed() {
        let a = DbKey::generate().unwrap();
        let b = DbKey::generate().unwrap();
        assert_ne!(a.hex(), b.hex());
        assert_eq!(a.hex().len(), 64);
        assert!(!format!("{a:?}").contains(a.hex()));
        assert!(DbKey::from_hex(a.hex()).is_some());
        assert!(DbKey::from_hex("abc").is_none());
    }

    #[test]
    fn a_new_database_is_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        let key = DbKey::generate().unwrap();
        Store::open_with_key(&path, &key).unwrap();
        assert_eq!(file_state(&path).unwrap(), FileState::Encrypted);
        assert!(Store::open_with_key(&path, &key).is_ok());
        let wrong = DbKey::generate().unwrap();
        assert!(Store::open_with_key(&path, &wrong).is_err());
    }

    #[test]
    fn an_old_plain_database_is_converted_with_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        {
            // The way earlier versions created it: no key.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE notes (t TEXT);
                 INSERT INTO notes VALUES ('Rechnung Stadtwerke');
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        }
        assert_eq!(file_state(&path).unwrap(), FileState::Plain);
        let key = DbKey::generate().unwrap();
        encrypt_in_place(&path, &key).unwrap();

        assert_eq!(file_state(&path).unwrap(), FileState::Encrypted);
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(10).any(|w| w == b"Stadtwerke"));
        let conn = Connection::open(&path).unwrap();
        unlock(&conn, &key).unwrap();
        let t: String = conn
            .query_row("SELECT t FROM notes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(t, "Rechnung Stadtwerke");
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 7);
        assert!(!sibling(&path, "encrypting").exists());
    }

    #[test]
    fn a_full_store_survives_the_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        Store::open_unencrypted_for_tests(&path).unwrap();
        let key = DbKey::generate().unwrap();
        let store = Store::open_with_key(&path, &key).unwrap();
        assert!(store.bundles().unwrap().len() >= 5);
        assert_eq!(file_state(&path).unwrap(), FileState::Encrypted);
    }
}
