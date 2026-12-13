//! `cliptown-storage`: inspect and clean ClipTown's local history without
//! launching the app (item 8).
//!
//! ```text
//! cliptown-storage locate
//! cliptown-storage stats   [--db PATH] [--top N]
//! cliptown-storage prune   [--db PATH] [--max-items N] [--max-gb G] [--soft-gb G]
//!                          [--large-mb M] [--apply] [--force]
//! cliptown-storage legacy  [--dir PATH] [--remove-imported --apply]
//! cliptown-storage vacuum  [--db PATH] [--apply] [--force]
//! ```
//!
//! Every command that changes anything is a dry run unless `--apply` is
//! given, and refuses to run while ClipTown is open unless `--force`.
//! `prune` uses the app's own retention rules (golden-tested), retires one
//! item per transaction, and re-verifies inside that transaction that an item
//! retired "because it is backed up" still has D1 *and* Neon receipts for its
//! current content. Output is JSON on stdout; errors go to stderr with the
//! CLI's exit codes (2 arguments, 5 local I/O).

mod planner;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use planner::{plan_retention, Budget, Candidate, Reason};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

const DB_FILE: &str = "clip-history.v2.db";
const LEGACY_FILES: &[&str] = &[
    "clip-history.v1.db",
    "clip-history.v1.json",
    "clip-vault.v1.json",
];
const IMPORTED_SUFFIX: &str = ".imported";
const APP_PROCESS: &str = "cliptown_app";

#[derive(Debug)]
struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        CliError {
            code: 2,
            message: message.into(),
        }
    }
    fn io(message: impl Into<String>) -> Self {
        CliError {
            code: 5,
            message: message.into(),
        }
    }
}

impl From<rusqlite::Error> for CliError {
    fn from(e: rusqlite::Error) -> Self {
        CliError::io(format!("database: {e}"))
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        CliError::io(format!("file: {e}"))
    }
}

type Result<T> = std::result::Result<T, CliError>;

/// Parsed `--flag value` / `--switch` arguments.
struct Args {
    command: String,
    values: BTreeMap<String, String>,
    switches: Vec<String>,
}

const SWITCHES: &[&str] = &["--apply", "--force", "--remove-imported", "--help"];
const VALUES: &[&str] = &[
    "--db",
    "--dir",
    "--top",
    "--max-items",
    "--max-gb",
    "--soft-gb",
    "--large-mb",
];

fn parse_args(raw: Vec<String>) -> Result<Args> {
    let mut iter = raw.into_iter();
    let command = iter.next().unwrap_or_else(|| "help".into());
    let mut values = BTreeMap::new();
    let mut switches = Vec::new();
    while let Some(arg) = iter.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n.to_owned(), Some(v.to_owned())),
            None => (arg.clone(), None),
        };
        if SWITCHES.contains(&name.as_str()) && inline.is_none() {
            switches.push(name);
        } else if VALUES.contains(&name.as_str()) {
            let value = match inline {
                Some(v) => v,
                None => iter
                    .next()
                    .ok_or_else(|| CliError::usage(format!("{name} needs a value")))?,
            };
            values.insert(name, value);
        } else {
            return Err(CliError::usage(format!(
                "unknown argument: {arg} (see --help)"
            )));
        }
    }
    Ok(Args {
        command,
        values,
        switches,
    })
}

impl Args {
    fn has(&self, switch: &str) -> bool {
        self.switches.iter().any(|s| s == switch)
    }
    fn number(&self, name: &str) -> Result<Option<f64>> {
        self.values
            .get(name)
            .map(|v| {
                v.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| CliError::usage(format!("{name} must be a non-negative number")))
            })
            .transpose()
    }
}

// ------------------------------------------------------------------ paths

/// Where the app keeps history (`getApplicationSupportDirectory()/ClipTown`).
fn candidate_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut dirs = vec![
        // macOS App Store / sandboxed builds (the installer's default).
        home.join("Library/Containers/com.cliptown.cliptownApp/Data/Library/Application Support/com.cliptown.cliptownApp/ClipTown"),
        // macOS unsandboxed (debug) builds.
        home.join("Library/Application Support/com.cliptown.cliptownApp/ClipTown"),
        // Linux.
        home.join(".local/share/com.cliptown.cliptown_app/ClipTown"),
        home.join(".local/share/cliptown_app/ClipTown"),
    ];
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        dirs.push(appdata.join("com.cliptown/cliptown_app/ClipTown"));
    }
    dirs
}

fn default_db(args: &Args) -> Result<PathBuf> {
    if let Some(db) = args.values.get("--db") {
        return Ok(PathBuf::from(db));
    }
    candidate_dirs()
        .into_iter()
        .map(|d| d.join(DB_FILE))
        .find(|p| p.is_file())
        .ok_or_else(|| CliError::io("no ClipTown history found; pass --db PATH (see `locate`)"))
}

fn default_dir(args: &Args) -> Result<PathBuf> {
    if let Some(dir) = args.values.get("--dir") {
        return Ok(PathBuf::from(dir));
    }
    candidate_dirs()
        .into_iter()
        .find(|d| d.is_dir())
        .ok_or_else(|| CliError::io("no ClipTown data directory found; pass --dir PATH"))
}

fn file_bytes(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Database plus its WAL and shared-memory sidecars.
fn db_footprint(path: &Path) -> u64 {
    file_bytes(path)
        + file_bytes(&with_suffix(path, "-wal"))
        + file_bytes(&with_suffix(path, "-shm"))
}

fn app_running() -> bool {
    Command::new("pgrep")
        .args(["-x", APP_PROCESS])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn require_app_closed(args: &Args) -> Result<()> {
    if args.has("--apply") && !args.has("--force") && app_running() {
        return Err(CliError::usage(
            "ClipTown is running; quit it first (or pass --force: SQLite locking keeps this safe, \
             but the app will not see the change until it reloads)",
        ));
    }
    Ok(())
}

fn open(path: &Path, write: bool) -> Result<Connection> {
    if !path.is_file() {
        return Err(CliError::io(format!("{} is not a file", path.display())));
    }
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(std::time::Duration::from_secs(10))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != 2 {
        return Err(CliError::io(format!(
            "{} is not a ClipTown v2 history (user_version {version})",
            path.display()
        )));
    }
    Ok(db)
}

// --------------------------------------------------------------- commands

fn locate() -> Result<Value> {
    let mut found = Vec::new();
    for dir in candidate_dirs() {
        if !dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        let mut total = 0u64;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            let bytes = if meta.is_dir() {
                dir_bytes(&entry.path())
            } else {
                meta.len()
            };
            total += bytes;
            files.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "bytes": bytes,
                "kind": classify(&entry.file_name().to_string_lossy(), meta.is_dir()),
            }));
        }
        files.sort_by(|a, b| b["bytes"].as_u64().cmp(&a["bytes"].as_u64()));
        found.push(json!({ "directory": dir, "total_bytes": total, "files": files }));
    }
    Ok(json!({ "data_directories": found }))
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn classify(name: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return if name == "models" {
            "on-device model"
        } else {
            "directory"
        };
    }
    if name.starts_with(DB_FILE) {
        "history (v2)"
    } else if name.contains(IMPORTED_SUFFIX) {
        "legacy, already imported (safe to remove)"
    } else if LEGACY_FILES.iter().any(|l| name.starts_with(l)) {
        "legacy, not yet imported (keep)"
    } else if name.starts_with("semantic-") {
        "semantic index (rebuildable)"
    } else if name == "settings.json" || name == "api-keys.json" {
        "settings"
    } else {
        "other"
    }
}

fn stats(args: &Args) -> Result<Value> {
    let path = default_db(args)?;
    let db = open(&path, false)?;
    let top = args.number("--top")?.unwrap_or(10.0) as i64;
    let (items, pinned, bytes, d1, neon, both): (i64, i64, i64, i64, i64, i64) = db.query_row(
        "SELECT count(*), coalesce(sum(pinned),0), coalesce(sum(byte_size),0),
                coalesce(sum(d1_sha256 = content_sha256),0),
                coalesce(sum(neon_sha256 = content_sha256),0),
                coalesce(sum(d1_sha256 = content_sha256 AND neon_sha256 = content_sha256),0)
         FROM clips",
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let mut by_kind = serde_json::Map::new();
    let mut stmt = db.prepare(
        "SELECT kind, count(*), coalesce(sum(byte_size),0) FROM clips GROUP BY kind ORDER BY 3 DESC",
    )?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (kind, count, kind_bytes) = row?;
        by_kind.insert(kind, json!({ "items": count, "bytes": kind_bytes }));
    }
    // Largest items: metadata only, never clip content.
    let mut largest = Vec::new();
    let mut stmt = db.prepare(
        "SELECT clip_id, kind, byte_size, pinned, created_at,
                (d1_sha256 = content_sha256 AND neon_sha256 = content_sha256)
         FROM clips ORDER BY byte_size DESC LIMIT ?",
    )?;
    for row in stmt.query_map([top], |r| {
        Ok(json!({
            "id": r.get::<_, String>(0)?,
            "kind": r.get::<_, String>(1)?,
            "bytes": r.get::<_, i64>(2)?,
            "pinned": r.get::<_, i64>(3)? == 1,
            "created_at_ms": r.get::<_, i64>(4)?,
            "backed_up_to_both": r.get::<_, Option<i64>>(5)?.unwrap_or(0) == 1,
        }))
    })? {
        largest.push(row?);
    }
    let vectors: i64 = db.query_row("SELECT count(*) FROM clip_vectors", [], |r| r.get(0))?;
    let free_pages: i64 = db.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let page_size: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    Ok(json!({
        "database": path,
        "file_bytes": db_footprint(&path),
        "reclaimable_bytes": free_pages * page_size,
        "items": items,
        "pinned": pinned,
        "payload_bytes": bytes,
        "backed_up": { "d1": d1, "neon": neon, "both": both, "neither_or_one": items - both },
        "vectors": vectors,
        "by_kind": by_kind,
        "largest": largest,
    }))
}

fn budget_from(args: &Args) -> Result<Budget> {
    let max_items = args
        .number("--max-items")?
        .map_or(Budget::DEFAULT_MAX_ITEMS, |n| n as i64);
    let max_bytes = args
        .number("--max-gb")?
        .map_or(Budget::DEFAULT_MAX_BYTES, |g| (g * 1e9) as i64);
    let soft = args.number("--soft-gb")?.map(|g| (g * 1e9) as i64);
    let large = args
        .number("--large-mb")?
        .map_or(Budget::DEFAULT_LARGE_ITEM_BYTES, |m| (m * 1e6) as i64);
    let budget = Budget::new(max_items, max_bytes, soft, large);
    budget.validate().map_err(CliError::usage)?;
    Ok(budget)
}

fn prune(args: &Args) -> Result<Value> {
    let path = default_db(args)?;
    let budget = budget_from(args)?;
    let apply = args.has("--apply");
    if apply {
        require_app_closed(args)?;
    }
    let mut db = open(&path, apply)?;
    let candidates: Vec<Candidate> = {
        let mut stmt = db.prepare(
            "SELECT clip_id, byte_size, sort_at, pinned,
                    coalesce(d1_sha256 = content_sha256 AND neon_sha256 = content_sha256, 0)
             FROM clips",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                bytes: r.get(1)?,
                sort_at_ms: r.get(2)?,
                pinned: r.get::<_, i64>(3)? == 1,
                backed_up_to_both: r.get::<_, i64>(4)? == 1,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let plan = plan_retention(&candidates, budget).map_err(CliError::io)?;
    let before = db_footprint(&path);
    let mut retired = Vec::new();
    let mut skipped = Vec::new();
    for r in &plan.retirements {
        if !apply {
            retired.push(json!({ "id": r.id, "reason": r.reason.name(), "bytes": r.bytes }));
            continue;
        }
        // One item per transaction; re-verify the backup under the lock.
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(i64, bool)> = tx
            .query_row(
                "SELECT rowid, coalesce(d1_sha256 = content_sha256 AND neon_sha256 = content_sha256, 0)
                 FROM clips WHERE clip_id = ?",
                params![r.id],
                |q| Ok((q.get(0)?, q.get::<_, i64>(1)? == 1)),
            )
            .optional()?;
        let Some((rowid, backed_up)) = row else {
            skipped.push(json!({ "id": r.id, "why": "already gone" }));
            continue;
        };
        if r.reason.requires_backup() && !backed_up {
            skipped.push(json!({ "id": r.id, "why": "backup no longer verified" }));
            continue;
        }
        tx.execute("DELETE FROM clips_fts WHERE rowid = ?", params![rowid])?;
        tx.execute("DELETE FROM clips WHERE clip_id = ?", params![r.id])?;
        tx.commit()?;
        retired.push(json!({ "id": r.id, "reason": r.reason.name(), "bytes": r.bytes }));
    }
    if apply && !retired.is_empty() {
        db.execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    let unsynced = plan
        .retirements
        .iter()
        .filter(|r| r.reason == Reason::HardLimitUnsynced)
        .count();
    Ok(json!({
        "database": path,
        "dry_run": !apply,
        "budget": {
            "max_items": budget.max_items, "max_bytes": budget.max_bytes,
            "soft_max_bytes": budget.soft_max_bytes, "large_item_bytes": budget.large_item_bytes,
        },
        "retired": retired,
        "skipped": skipped,
        "retired_unsynced": unsynced,
        "remaining_items": plan.remaining_items,
        "remaining_payload_bytes": plan.remaining_bytes,
        "over_budget_with_pinned_only": plan.over_budget_with_pinned_only,
        "file_bytes_before": before,
        "file_bytes_after": if apply { db_footprint(&path) } else { before },
        "note": if apply { Value::Null } else { json!("dry run: pass --apply to retire these items") },
    }))
}

fn legacy(args: &Args) -> Result<Value> {
    let dir = default_dir(args)?;
    let remove = args.has("--remove-imported");
    let apply = args.has("--apply");
    if remove && apply {
        require_app_closed(args)?;
    }
    let mut imported = Vec::new();
    let mut pending = Vec::new();
    let mut freed = 0u64;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !LEGACY_FILES.iter().any(|l| name.starts_with(l)) || !entry.metadata()?.is_file() {
            continue;
        }
        let bytes = entry.metadata()?.len();
        if name.contains(IMPORTED_SUFFIX) {
            // Only files the app already imported (and renamed) are removable.
            if remove && apply {
                fs::remove_file(entry.path())?;
                freed += bytes;
            }
            imported.push(json!({ "name": name, "bytes": bytes }));
        } else {
            pending.push(json!({ "name": name, "bytes": bytes }));
        }
    }
    Ok(json!({
        "directory": dir,
        "already_imported": imported,
        "not_yet_imported": pending,
        "removed": remove && apply,
        "freed_bytes": freed,
        "note": if !pending.is_empty() {
            json!("not-yet-imported files are kept: open ClipTown (Settings › Retry import) to import them")
        } else if remove && !apply {
            json!("dry run: pass --apply to delete the already-imported files")
        } else { Value::Null },
    }))
}

fn vacuum(args: &Args) -> Result<Value> {
    let path = default_db(args)?;
    let apply = args.has("--apply");
    if apply {
        require_app_closed(args)?;
    }
    let before = db_footprint(&path);
    let db = open(&path, apply)?;
    let free_pages: i64 = db.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let page_size: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    if apply {
        db.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    Ok(json!({
        "database": path,
        "dry_run": !apply,
        "reclaimable_bytes": free_pages * page_size,
        "file_bytes_before": before,
        "file_bytes_after": if apply { db_footprint(&path) } else { before },
    }))
}

const HELP: &str = "cliptown-storage: inspect and clean ClipTown history without opening the app

  locate                         list ClipTown data directories and what is in them
  stats   [--db PATH] [--top N]  items, bytes by kind, backup coverage, largest items
  prune   [--db PATH] [--max-items N] [--max-gb G] [--soft-gb G] [--large-mb M] [--apply]
                                 retire items with the app's rules (dry run by default)
  legacy  [--dir PATH] [--remove-imported --apply]
                                 list old encrypted history; remove already-imported copies
  vacuum  [--db PATH] [--apply]  rewrite the database to return free space to the disk

Changes need --apply and ClipTown closed (or --force). Output is JSON.";

fn run(raw: Vec<String>) -> Result<Option<Value>> {
    let args = parse_args(raw)?;
    if args.has("--help") {
        println!("{HELP}");
        return Ok(None);
    }
    match args.command.as_str() {
        "locate" => locate().map(Some),
        "stats" => stats(&args).map(Some),
        "prune" => prune(&args).map(Some),
        "legacy" => legacy(&args).map(Some),
        "vacuum" => vacuum(&args).map(Some),
        "help" | "-h" | "--help" => {
            println!("{HELP}");
            Ok(None)
        }
        other => Err(CliError::usage(format!(
            "unknown command: {other} (see --help)"
        ))),
    }
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(Some(value)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cliptown-storage: {}", e.message);
            ExitCode::from(e.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app's v2 schema (subset needed here; see local_clip_database.dart).
    fn fixture(dir: &Path) -> PathBuf {
        let path = dir.join(DB_FILE);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA user_version = 2;
             CREATE TABLE clips (
               rowid INTEGER PRIMARY KEY, clip_id TEXT NOT NULL UNIQUE, kind TEXT NOT NULL,
               title TEXT NOT NULL, body TEXT, created_at INTEGER NOT NULL,
               sort_at INTEGER NOT NULL, pinned INTEGER NOT NULL DEFAULT 0,
               byte_size INTEGER NOT NULL, content_sha256 TEXT NOT NULL,
               d1_sha256 TEXT, neon_sha256 TEXT) STRICT;
             CREATE TABLE clip_blobs (clip_id TEXT PRIMARY KEY REFERENCES clips (clip_id)
               ON DELETE CASCADE, data BLOB NOT NULL) STRICT, WITHOUT ROWID;
             CREATE TABLE clip_vectors (clip_id TEXT NOT NULL REFERENCES clips (clip_id)
               ON DELETE CASCADE, space TEXT NOT NULL, PRIMARY KEY (clip_id, space)) STRICT;
             CREATE VIRTUAL TABLE clips_fts USING fts5 (title, body, extra, content = '',
               contentless_delete = 1);",
        )
        .unwrap();
        // c0..c9: oldest first; c8 is large and backed up to both; c9 pinned.
        for i in 0..10i64 {
            let large = i == 8;
            let bytes: i64 = if large { 3_000_000 } else { 200_000 };
            let sha = format!("sha{i}");
            let both = if large || i == 1 {
                Some(sha.clone())
            } else {
                None
            };
            db.execute(
                "INSERT INTO clips (clip_id, kind, title, body, created_at, sort_at, pinned,
                   byte_size, content_sha256, d1_sha256, neon_sha256)
                 VALUES (?1, 'text', ?1, 'body', ?2, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![format!("c{i}"), i, (i == 9) as i64, bytes, sha, both],
            )
            .unwrap();
            let rowid = db.last_insert_rowid();
            db.execute(
                "INSERT INTO clips_fts (rowid, title, body, extra) VALUES (?, ?, 'body', '')",
                params![rowid, format!("c{i}")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO clip_blobs (clip_id, data) VALUES (?, zeroblob(?))",
                params![format!("c{i}"), bytes],
            )
            .unwrap();
        }
        path
    }

    fn args(list: &[&str]) -> Args {
        parse_args(list.iter().map(|s| s.to_string()).collect()).unwrap()
    }

    #[test]
    fn prune_is_a_dry_run_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path());
        let db_arg = db.to_str().unwrap();
        let out = prune(&args(&["prune", "--db", db_arg, "--max-items", "5"])).unwrap();
        assert_eq!(out["dry_run"], true);
        assert_eq!(
            out["retired"].as_array().unwrap().len(),
            4,
            "9 unpinned -> 5"
        );
        let count: i64 = open(&db, false)
            .unwrap()
            .query_row("SELECT count(*) FROM clips", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 10, "nothing deleted");
    }

    #[test]
    fn prune_applies_one_item_at_a_time_and_cleans_dependents() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path());
        let db_arg = db.to_str().unwrap();
        // 4.6 MB payload; soft 2 MB, large items >= 1 MB: the backed-up large
        // c8 goes first, then nothing unsynced while under the hard limit.
        let out = prune(&args(&[
            "prune",
            "--db",
            db_arg,
            "--max-gb",
            "0.005",
            "--soft-gb",
            "0.002",
            "--large-mb",
            "1",
            "--apply",
            "--force",
        ]))
        .unwrap();
        let retired: Vec<&str> = out["retired"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(retired, vec!["c8"]);
        assert_eq!(out["retired_unsynced"], 0);
        let conn = open(&db, false).unwrap();
        let blobs: i64 = conn
            .query_row(
                "SELECT count(*) FROM clip_blobs WHERE clip_id = 'c8'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blobs, 0, "blob removed by cascade");
        let fts: i64 = conn
            .query_row(
                "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH 'c8'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts, 0, "search index entry removed");
    }

    #[test]
    fn a_stale_receipt_stops_a_backup_based_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path());
        // Content changed after upload: receipts no longer match.
        Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE clips SET content_sha256 = 'new' WHERE clip_id = 'c8'",
                [],
            )
            .unwrap();
        let out = prune(&args(&[
            "prune",
            "--db",
            db.to_str().unwrap(),
            "--max-gb",
            "0.005",
            "--soft-gb",
            "0.002",
            "--large-mb",
            "1",
            "--apply",
            "--force",
        ]))
        .unwrap();
        assert!(out["retired"].as_array().unwrap().is_empty());
    }

    #[test]
    fn stats_reports_backup_coverage_without_content() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path());
        let out = stats(&args(&[
            "stats",
            "--db",
            db.to_str().unwrap(),
            "--top",
            "2",
        ]))
        .unwrap();
        assert_eq!(out["items"], 10);
        assert_eq!(out["backed_up"]["both"], 2);
        assert_eq!(out["largest"][0]["id"], "c8");
        assert!(
            !out.to_string().contains("body"),
            "no clip content in output"
        );
    }

    #[test]
    fn legacy_only_removes_already_imported_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("clip-history.v1.db.imported"), [0u8; 100]).unwrap();
        fs::write(dir.path().join("clip-history.v1.db"), [0u8; 50]).unwrap();
        let d = dir.path().to_str().unwrap();
        let dry = legacy(&args(&["legacy", "--dir", d, "--remove-imported"])).unwrap();
        assert_eq!(dry["freed_bytes"], 0);
        let out = legacy(&args(&[
            "legacy",
            "--dir",
            d,
            "--remove-imported",
            "--apply",
            "--force",
        ]))
        .unwrap();
        assert_eq!(out["freed_bytes"], 100);
        assert!(!dir.path().join("clip-history.v1.db.imported").exists());
        assert!(
            dir.path().join("clip-history.v1.db").exists(),
            "unimported kept"
        );
    }

    #[test]
    fn rejects_unknown_arguments_and_bad_numbers() {
        assert_eq!(
            parse_args(vec!["prune".into(), "--nope".into()])
                .err()
                .unwrap()
                .code,
            2
        );
        let a = args(&["prune", "--max-gb", "-1"]);
        assert_eq!(a.number("--max-gb").err().unwrap().code, 2);
    }
}
