//! Read-only first recovery slice. Does not open SQLite, launch the GUI,
//! access keyrings, connect to a service, or delete files.
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn regular_file_bytes(path: &Path, optional: bool) -> io::Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(m.len()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        )),
        Err(e) if optional && e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn inspect(path: &Path) -> io::Result<(u64, u64, u64)> {
    Ok((
        regular_file_bytes(path, false)?,
        regular_file_bytes(&sidecar(path, "-wal"), true)?,
        regular_file_bytes(&sidecar(path, "-shm"), true)?,
    ))
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .ok_or("usage: cliptown-storage-doctor DATABASE")?;
    if args.next().is_some() {
        return Err("usage: cliptown-storage-doctor DATABASE".into());
    }
    let (db, wal, shm) = inspect(Path::new(&path))?;
    let total = db
        .checked_add(wal)
        .and_then(|v| v.checked_add(shm))
        .ok_or("size overflow")?;
    println!(
        "{}",
        serde_json::json!({
            "schema_version": 1,
            "read_only": true,
            "database_bytes": db,
            "wal_bytes": wal,
            "shm_bytes": shm,
            "total_logical_bytes": total,
            "snapshot_consistent": false,
            "other_files_included": false
        })
    );
    Ok(())
}

fn main() {
    if run().is_err() {
        eprintln!("storage doctor: unable to inspect; pass one existing regular database file");
        std::process::exit(5);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_sidecars_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("history.sqlite");
        fs::write(&db, [0; 11]).unwrap();
        fs::write(sidecar(&db, "-wal"), [0; 7]).unwrap();
        assert_eq!(inspect(&db).unwrap(), (11, 7, 0));
        assert_eq!(fs::metadata(&db).unwrap().len(), 11);
    }

    #[test]
    fn rejects_non_files_and_missing_database() {
        let dir = tempfile::tempdir().unwrap();
        assert!(inspect(dir.path()).is_err());
        assert!(inspect(&dir.path().join("missing")).is_err());
    }
}
