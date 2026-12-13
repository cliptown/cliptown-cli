//! Candidate protocol shared with Flutter. This is a diagnostic guard only:
//! a successful acquisition does not enable any mutation of history.
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path, time::Duration};

pub const LOCK_NAME: &str = ".cliptown-storage-lock-v1.sqlite3";

pub struct LifetimeLock {
    _connection: Connection,
}

impl LifetimeLock {
    /// Probe an existing sentinel. Never create, remove, replace or vacuum it.
    pub fn acquire(directory: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let canonical = directory.canonicalize()?;
        let path = canonical.join(LOCK_NAME);
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err("expected existing regular storage lifetime lock".into());
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::ZERO)?;
        let mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if mode != "delete" {
            return Err("storage lifetime lock requires delete journal mode".into());
        }
        connection.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(Self {
            _connection: connection,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_sentinel_contends_and_recovers_after_release() {
        let dir = tempfile::tempdir().unwrap();
        assert!(LifetimeLock::acquire(dir.path()).is_err());
        let sentinel = dir.path().join(LOCK_NAME);
        let initializer = Connection::open(&sentinel).unwrap();
        drop(initializer);
        let first = LifetimeLock::acquire(dir.path()).unwrap();
        assert!(LifetimeLock::acquire(dir.path()).is_err());
        drop(first);
        assert!(LifetimeLock::acquire(dir.path()).is_ok());
        assert!(sentinel.is_file());
    }

    #[test]
    fn child_lock_probe() {
        let Ok(directory) = std::env::var("CLIPTOWN_LOCK_TEST_CHILD") else {
            return;
        };
        let expect_busy = std::env::var_os("CLIPTOWN_LOCK_TEST_EXPECT_BUSY").is_some();
        assert_eq!(
            LifetimeLock::acquire(Path::new(&directory)).is_err(),
            expect_busy
        );
    }

    #[test]
    fn excludes_an_independent_process_and_releases() {
        let dir = tempfile::tempdir().unwrap();
        drop(Connection::open(dir.path().join(LOCK_NAME)).unwrap());
        let first = LifetimeLock::acquire(dir.path()).unwrap();
        let run_child = |busy: bool| {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args([
                "--exact",
                "lifetime_lock::tests::child_lock_probe",
                "--nocapture",
            ]);
            child.env("CLIPTOWN_LOCK_TEST_CHILD", dir.path());
            child.env_remove("CLIPTOWN_LOCK_TEST_EXPECT_BUSY");
            if busy {
                child.env("CLIPTOWN_LOCK_TEST_EXPECT_BUSY", "1");
            }
            let output = child.output().unwrap();
            assert!(output.status.success(), "{:?}", output);
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        };
        run_child(true);
        drop(first);
        run_child(false);
    }
}
