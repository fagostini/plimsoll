use crate::volume::Volume;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 1;

pub const SCHEMA: &str = "
CREATE TABLE device (
  id INTEGER PRIMARY KEY,
  serial TEXT NOT NULL UNIQUE,
  label TEXT,
  location TEXT
);
CREATE TABLE volume (
  id INTEGER PRIMARY KEY,
  uuid TEXT NOT NULL UNIQUE,
  device_id INTEGER NOT NULL REFERENCES device,
  label TEXT NOT NULL,
  fstype TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'working',
  last_mount TEXT
);
CREATE TABLE scan (
  id INTEGER PRIMARY KEY,
  volume_id INTEGER NOT NULL REFERENCES volume,
  prefix BLOB NOT NULL,           -- scanned subtree, relative to volume root
  started INTEGER NOT NULL,
  finished INTEGER,               -- NULL = interrupted
  files INTEGER NOT NULL DEFAULT 0,
  hashed INTEGER NOT NULL DEFAULT 0,
  bytes_hashed INTEGER NOT NULL DEFAULT 0,
  errors INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE file (
  id INTEGER PRIMARY KEY,
  volume_id INTEGER NOT NULL REFERENCES volume,
  path BLOB NOT NULL,             -- raw bytes, relative to volume root
  size INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  inode INTEGER,
  hash BLOB,                      -- blake3; NULL = not hashed yet
  hashed_at INTEGER,
  verified_at INTEGER,
  seen_at INTEGER NOT NULL REFERENCES scan,
  state TEXT NOT NULL DEFAULT 'ok' CHECK (state IN ('ok', 'gone', 'corrupt')),
  UNIQUE (volume_id, path)
);
CREATE INDEX file_hash ON file(hash);
CREATE INDEX file_size ON file(size);
";

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    base.join("plimsoll/ledger.db")
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let db = Connection::open(path).with_context(|| format!("cannot open ledger {}", path.display()))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
    let v: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match v {
        0 => db.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version={SCHEMA_VERSION}; COMMIT;"))?,
        SCHEMA_VERSION => {}
        _ => bail!("ledger {} has schema v{v}; this plimsoll understands v{SCHEMA_VERSION}", path.display()),
    }
    Ok(db)
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Insert or refresh device + volume rows; returns volume id.
/// An auto-detected label never overwrites one the user set with --label.
pub fn upsert_volume(db: &Connection, v: &Volume, label_explicit: bool) -> Result<i64> {
    // Phones travel with you: a copy, but never an offsite one.
    let loc = v.is_phone().then_some("mobile");
    db.execute("INSERT INTO device(serial, location) VALUES (?1, ?2) ON CONFLICT(serial) DO NOTHING", params![v.device_serial, loc])?;
    let dev: i64 = db.query_row("SELECT id FROM device WHERE serial=?1", [&v.device_serial], |r| r.get(0))?;

    let existing: Option<i64> =
        db.query_row("SELECT device_id FROM volume WHERE uuid=?1", [&v.uuid], |r| r.get(0)).optional()?;
    if let Some(old) = existing.filter(|&d| d != dev) {
        // Cloned drive, or an exFAT serial collision. Don't silently merge two disks.
        bail!(
            "volume {} was last seen on another device (id {old}); refusing to merge. \
             Possibly a cloned drive or a FAT/exFAT serial collision.",
            v.uuid
        );
    }
    let mount = v.mount_point.to_string_lossy();
    db.execute(
        "INSERT INTO volume(uuid, device_id, label, fstype, last_mount) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(uuid) DO UPDATE SET label=CASE WHEN ?6 THEN excluded.label ELSE label END,
           fstype=excluded.fstype, last_mount=excluded.last_mount",
        params![v.uuid, dev, v.label, v.fstype, mount, label_explicit],
    )?;
    Ok(db.query_row("SELECT id FROM volume WHERE uuid=?1", [&v.uuid], |r| r.get(0))?)
}
