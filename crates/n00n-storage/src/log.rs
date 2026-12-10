use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::paths;

const LOG_FILE_NAME: &str = "n00n.log";
const LOCK_FILE_NAME: &str = "n00n.log.lock";
pub const DEFAULT_MAX_BYTES: u64 = 200 * 1024 * 1024;
pub const DEFAULT_MAX_FILES: u32 = 10;

fn file_path(dir: &Path, index: u32) -> PathBuf {
    if index == 0 {
        dir.join(LOG_FILE_NAME)
    } else {
        dir.join(format!("n00n.{index}.log"))
    }
}

fn flock_exclusive(file: &File) -> io::Result<()> {
    file.lock()
}

/// Logs used to live in the state dir. Move any leftover `n00n.*.log` files
/// to the logs dir once. Never overwrites: on any conflict or rename failure
/// the source file stays where it is.
fn migrate_stale_logs(old_dir: &Path, new_dir: &Path) {
    if old_dir == new_dir {
        return;
    }
    let Ok(entries) = fs::read_dir(old_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == LOCK_FILE_NAME {
            fs::remove_file(entry.path()).ok();
            continue;
        }
        if !name.starts_with("n00n.")
            || !std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
        {
            continue;
        }
        let dst = new_dir.join(name);
        if !dst.exists() {
            fs::rename(entry.path(), &dst).ok();
        }
    }
}

pub struct RotatingFileWriter {
    dir: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
    max_files: u32,
}

impl RotatingFileWriter {
    /// # Errors
    /// Returns an error if the logs directory cannot be determined or created,
    /// or the log file cannot be opened.
    pub fn new(max_bytes: u64, max_files: u32) -> io::Result<Self> {
        let logs = paths::logs_dir()?;
        if let Ok(state) = paths::state_dir() {
            migrate_stale_logs(&state, &logs);
        }
        Self::with_limits(&logs, max_bytes, max_files)
    }

    fn with_limits(dir: &Path, max_bytes: u64, max_files: u32) -> io::Result<Self> {
        let dir = dir.to_path_buf();
        let path = file_path(&dir, 0);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            dir,
            file,
            written,
            max_bytes,
            max_files,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;

        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK_FILE_NAME))?;
        flock_exclusive(&lock)?;

        let primary = file_path(&self.dir, 0);
        #[cfg(unix)]
        let needs_rotate = {
            let our_inode = self.file.metadata()?.ino();
            match fs::metadata(&primary) {
                Ok(m) => m.ino() == our_inode,
                Err(_) => true,
            }
        };
        #[cfg(not(unix))]
        let needs_rotate = true;

        let last = self.max_files.saturating_sub(1);
        if needs_rotate && last == 0 {
            // No backups to keep: truncate in place so every open append
            // handle keeps writing to the reachable primary path. Skip when
            // another writer already truncated it.
            let log = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&primary)?;
            if log.metadata()?.len() >= self.max_bytes {
                log.set_len(0)?;
            }
        } else if needs_rotate {
            // `rotate()` runs inside `RotatingFileWriter::write`, while the subscriber's
            // writer mutex is held. Logging through `tracing::warn!` here would re-enter
            // the writer and deadlock, so rotation diagnostics must go directly to stderr.
            let oldest = file_path(&self.dir, last);
            match fs::remove_file(&oldest) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!("n00n: log rotate remove {}: {e}", oldest.display());
                }
            }

            for i in (0..last).rev() {
                let src = file_path(&self.dir, i);
                if src.exists() {
                    let dst = file_path(&self.dir, i + 1);
                    if let Err(e) = fs::rename(&src, &dst) {
                        eprintln!(
                            "n00n: log rotate rename {} -> {}: {e}",
                            src.display(),
                            dst.display()
                        );
                    }
                }
            }
        }

        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&primary)?;
        self.written = self.file.metadata()?.len();

        Ok(())
    }
}

impl Write for RotatingFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written >= self.max_bytes
            && let Err(e) = self.rotate()
        {
            eprintln!("n00n: log rotation failed: {e}");
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    const TEST_MAX_BYTES: u64 = 32;
    const TEST_MAX_FILES: u32 = 3;

    fn test_writer(dir: &Path) -> RotatingFileWriter {
        RotatingFileWriter::with_limits(dir, TEST_MAX_BYTES, TEST_MAX_FILES).unwrap()
    }

    #[test]
    fn write_creates_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = test_writer(tmp.path());
        w.write_all(b"hello\n").unwrap();
        w.flush().unwrap();

        let contents = fs::read_to_string(file_path(tmp.path(), 0)).unwrap();
        assert_eq!(contents, "hello\n");
    }

    #[test]
    fn rotates_when_size_exceeded() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = test_writer(tmp.path());

        let filler = "x".repeat(usize::try_from(TEST_MAX_BYTES).unwrap());
        w.write_all(filler.as_bytes()).unwrap();
        w.flush().unwrap();

        w.write_all(b"after").unwrap();
        w.flush().unwrap();

        let current = fs::read_to_string(file_path(tmp.path(), 0)).unwrap();
        assert_eq!(current, "after");

        let rotated = fs::read_to_string(file_path(tmp.path(), 1)).unwrap();
        assert_eq!(rotated, filler);
    }

    #[test]
    fn evicts_oldest_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = test_writer(tmp.path());

        let chunk = "x".repeat(usize::try_from(TEST_MAX_BYTES).unwrap());
        for _ in 0..TEST_MAX_FILES + 2 {
            w.write_all(chunk.as_bytes()).unwrap();
            w.flush().unwrap();
        }

        w.write_all(b"final").unwrap();
        w.flush().unwrap();

        assert!(!file_path(tmp.path(), TEST_MAX_FILES).exists());
    }

    #[test]
    fn zero_max_files_rotates_without_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = RotatingFileWriter::with_limits(tmp.path(), TEST_MAX_BYTES, 0).unwrap();

        let filler = "x".repeat(usize::try_from(TEST_MAX_BYTES).unwrap());
        w.write_all(filler.as_bytes()).unwrap();
        w.flush().unwrap();
        w.write_all(b"after").unwrap();
        w.flush().unwrap();

        let current = fs::read_to_string(file_path(tmp.path(), 0)).unwrap();
        assert_eq!(current, "after");
    }

    #[test_case(0 ; "zero_max_files")]
    #[test_case(1 ; "one_max_file")]
    fn rotation_without_backups_truncates_shared_primary(max_files: u32) {
        let tmp = tempfile::tempdir().unwrap();
        let primary = file_path(tmp.path(), 0);
        let mut w1 =
            RotatingFileWriter::with_limits(tmp.path(), TEST_MAX_BYTES, max_files).unwrap();
        let mut w2 =
            RotatingFileWriter::with_limits(tmp.path(), TEST_MAX_BYTES, max_files).unwrap();

        let filler = "x".repeat(usize::try_from(TEST_MAX_BYTES).unwrap());
        w1.write_all(filler.as_bytes()).unwrap();
        w1.flush().unwrap();
        w2.write_all(filler.as_bytes()).unwrap();
        w2.flush().unwrap();
        w1.write_all(b"from-w1").unwrap();
        w1.flush().unwrap();
        assert_eq!(fs::read_to_string(&primary).unwrap(), "from-w1");

        // w2 still counts a full file, so it enters rotate() with a stale
        // count and must not truncate w1's fresh write.
        w2.write_all(b"from-w2").unwrap();
        w2.flush().unwrap();
        assert_eq!(fs::read_to_string(&primary).unwrap(), "from-w1from-w2");
        assert!(!file_path(tmp.path(), 1).exists());
    }

    #[test]
    fn resumes_existing_file_size() {
        let tmp = tempfile::tempdir().unwrap();

        {
            let mut w = test_writer(tmp.path());
            w.write_all(b"preexisting-data-that-is-long-enough")
                .unwrap();
            w.flush().unwrap();
        }

        let mut w = test_writer(tmp.path());
        w.write_all(b"new").unwrap();
        w.flush().unwrap();

        assert!(
            file_path(tmp.path(), 1).exists(),
            "should have rotated on first write since pre-existing data exceeded threshold"
        );
    }

    #[test]
    fn migrates_only_log_files_and_removes_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("state");
        let new = tmp.path().join("logs");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        for name in [
            LOG_FILE_NAME,
            "n00n.1.log",
            LOCK_FILE_NAME,
            "cwd_latest.json",
        ] {
            fs::write(old.join(name), "").unwrap();
        }

        migrate_stale_logs(&old, &new);

        assert!(new.join(LOG_FILE_NAME).exists());
        assert!(new.join("n00n.1.log").exists());
        assert!(!old.join(LOG_FILE_NAME).exists());
        assert!(!old.join(LOCK_FILE_NAME).exists());
        assert!(old.join("cwd_latest.json").exists());
    }

    #[test]
    fn migration_never_overwrites_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("state");
        let new = tmp.path().join("logs");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(old.join(LOG_FILE_NAME), "old").unwrap();
        fs::write(new.join(LOG_FILE_NAME), "existing").unwrap();

        migrate_stale_logs(&old, &new);

        assert_eq!(
            fs::read_to_string(new.join(LOG_FILE_NAME)).unwrap(),
            "existing"
        );
        assert_eq!(fs::read_to_string(old.join(LOG_FILE_NAME)).unwrap(), "old");
    }

    #[test]
    fn migration_keeps_live_lock_when_dirs_are_same() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(LOCK_FILE_NAME), "").unwrap();

        migrate_stale_logs(tmp.path(), tmp.path());

        assert!(tmp.path().join(LOCK_FILE_NAME).exists());
    }

    #[test]
    fn two_writers_no_data_loss() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w1 = test_writer(tmp.path());
        let mut w2 = test_writer(tmp.path());

        let filler = "x".repeat(usize::try_from(TEST_MAX_BYTES).unwrap());
        w1.write_all(filler.as_bytes()).unwrap();
        w1.flush().unwrap();

        w1.write_all(b"from-w1").unwrap();
        w1.flush().unwrap();

        w2.write_all(b"from-w2").unwrap();
        w2.flush().unwrap();

        let all_content: String = (0..TEST_MAX_FILES)
            .filter_map(|i| fs::read_to_string(file_path(tmp.path(), i)).ok())
            .collect();
        assert!(all_content.contains("from-w1"));
        assert!(all_content.contains("from-w2"));
    }
}
