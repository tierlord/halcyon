//! The log file, for finding out later what went wrong. It holds warnings
//! and connection events, no mail text. Two files of bounded size.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_BYTES: u64 = 2 * 1024 * 1024;

pub fn path_for(db: &Path) -> PathBuf {
    db.with_file_name("logs").join("halcyon.log")
}

struct Inner {
    path: PathBuf,
    file: File,
    written: u64,
}

fn open(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Writes to the file and to stderr.
#[derive(Clone)]
pub struct LogWriter(Arc<Mutex<Option<Inner>>>);

impl LogWriter {
    /// Without a writable folder only stderr remains; that must not keep
    /// Halcyon from starting.
    pub fn new(path: PathBuf) -> Self {
        let inner = (|| {
            std::fs::create_dir_all(path.parent()?).ok()?;
            let file = open(&path).ok()?;
            let written = file.metadata().ok()?.len();
            Some(Inner {
                path,
                file,
                written,
            })
        })();
        LogWriter(Arc::new(Mutex::new(inner)))
    }
}

impl Inner {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<()> {
        if self.written > MAX_BYTES {
            std::fs::rename(&self.path, self.path.with_extension("old.log"))?;
            self.file = open(&self.path)?;
            self.written = 0;
        }
        self.file.write_all(buf)?;
        self.written += buf.len() as u64;
        Ok(())
    }
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Ok(mut inner) = self.0.lock()
            && let Some(inner) = inner.as_mut()
        {
            let _ = inner.write(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_stays_small() {
        let dir = std::env::temp_dir().join(format!("halcyon-log-{}", std::process::id()));
        let path = dir.join("logs").join("halcyon.log");
        let mut log = LogWriter::new(path.clone());
        let line = [b'x'; 64 * 1024];
        for _ in 0..100 {
            log.0
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .write(&line)
                .unwrap();
        }
        log.flush().unwrap();
        let size = |p: &Path| std::fs::metadata(p).unwrap().len();
        assert!(size(&path) + size(&path.with_extension("old.log")) < 5 * 1024 * 1024);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
