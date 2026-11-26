use crate::volume::Volume;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 2;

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
  hash BLOB,                      -- blake3; NULL = not hashed yet (cloud: no local twin)
  sha1 BLOB,                      -- to match cloud copies (providers report SHA-1, not BLAKE3)
  hashed_at INTEGER,
  verified_at INTEGER,
  seen_at INTEGER NOT NULL REFERENCES scan,
  state TEXT NOT NULL DEFAULT 'ok' CHECK (state IN ('ok', 'gone', 'corrupt')),
  UNIQUE (volume_id, path)
);
CREATE INDEX file_hash ON file(hash);
CREATE INDEX file_size ON file(size);
CREATE INDEX file_sha1 ON file(sha1);
";

/// v1 → v2: SHA-1 next to BLAKE3, to match cloud copies by their provider hash.
const V2: &str = "ALTER TABLE file ADD COLUMN sha1 BLOB; CREATE INDEX file_sha1 ON file(sha1);";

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
        1 => {
            db.execute_batch(&format!("BEGIN; {V2} PRAGMA user_version={SCHEMA_VERSION}; COMMIT;"))?;
            eprintln!("note: ledger upgraded; the next scan of each volume re-reads files once to add SHA-1");
        }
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
    let loc = if v.is_phone() { Some("mobile") } else if v.is_cloud() { Some("cloud") } else { None };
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

/// Cloud rows only carry the provider's SHA-1; give them the BLAKE3 of a local
/// file with the same SHA-1 and size, so copy accounting treats them like any copy.
/// A cloud file with no local twin stays unhashed (counted as its own single copy).
pub fn match_cloud(db: &Connection) -> Result<usize> {
    Ok(db.execute(
        "UPDATE file SET hash = (SELECT l.hash FROM file l WHERE l.sha1 = file.sha1 AND l.size = file.size
                                 AND l.hash IS NOT NULL AND l.id != file.id LIMIT 1),
           hashed_at = ?1
         WHERE hash IS NULL AND sha1 IS NOT NULL
           AND volume_id IN (SELECT id FROM volume WHERE fstype LIKE 'rclone:%')",
        [now()],
    )?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn cloud_rows_take_the_blake3_of_their_local_twin() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "{}
             INSERT INTO device(id, serial) VALUES (1, 'disk'), (2, 'rclone:P');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES (1, 'u', 1, 'L', 'ext4'), (2, 'rclone:P', 2, 'P', 'rclone:protondrive');
             INSERT INTO scan(id, volume_id, prefix, started) VALUES (1, 1, x'', 0);
             INSERT INTO file(volume_id, path, size, mtime_ns, hash, sha1, seen_at) VALUES
               (1, 'a', 10, 0, x'aa', x'01', 1),
               (2, 'a', 10, 0, NULL, x'01', 1),  -- twin
               (2, 'b', 11, 0, NULL, x'01', 1),  -- same sha1, other size: no match
               (2, 'c', 10, 0, NULL, x'02', 1);  -- same size, other content",
            super::SCHEMA
        ))
        .unwrap();
        assert_eq!(super::match_cloud(&db).unwrap(), 3);
        let h: Vec<Option<Vec<u8>>> = db
            .prepare("SELECT hash FROM file WHERE volume_id = 2 ORDER BY path").unwrap()
            .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(h, [Some(vec![0xaa]), None, None]);
    }
}
