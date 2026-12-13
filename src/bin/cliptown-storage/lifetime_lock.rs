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

    #[test]
    fn child_holds_until_terminated() {
        let Ok(directory) = std::env::var("CLIPTOWN_CRASH_TEST_CHILD") else {
            return;
        };
        let directory = Path::new(&directory);
        let _guard = LifetimeLock::acquire(directory).unwrap();
        fs::write(directory.join("ready"), b"locked").unwrap();
        // Never release voluntarily; parent terminates this test process.
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn terminated_owner_releases_lock_without_removing_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join(LOCK_NAME);
        drop(Connection::open(&sentinel).unwrap());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lifetime_lock::tests::child_holds_until_terminated",
                "--nocapture",
            ])
            .env("CLIPTOWN_CRASH_TEST_CHILD", dir.path())
            .spawn()
            .unwrap();

        // Perform assertions only after killing/reaping the child, so an
        // assertion failure cannot strand the synthetic lock holder.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            if dir.path().join("ready").is_file() {
                ready = true;
                break;
            }
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let blocked = ready && LifetimeLock::acquire(dir.path()).is_err();
        let killed = child.kill();
        let _ = child.wait();
        assert!(ready, "child never acquired lock");
        assert!(blocked, "parent acquired while child held lock");
        killed.unwrap();
        assert!(sentinel.is_file());
        assert!(LifetimeLock::acquire(dir.path()).is_ok());
    }

}
