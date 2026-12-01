use crate::volume::Volume;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 5;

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
  last_mount TEXT,
  hidden INTEGER NOT NULL DEFAULT 0  -- scan includes dot-files; set by scan --hidden/--no-hidden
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
  errors INTEGER NOT NULL DEFAULT 0,
  root TEXT                       -- path given to the scan, so a rescan covers the same ground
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
CREATE INDEX file_hash ON file(hash, state, volume_id); -- covering: copy counts never touch the table
CREATE INDEX file_size ON file(size);
CREATE INDEX file_sha1 ON file(sha1);
CREATE TABLE tag (                -- by content, so a tag follows every copy and outlives them
  name TEXT NOT NULL COLLATE NOCASE,
  hash BLOB NOT NULL,             -- blake3
  seen TEXT NOT NULL,             -- VOLUME:/path when tagged, to name it if every copy is lost
  PRIMARY KEY (name, hash)
) WITHOUT ROWID;
";

/// v1 → v2: SHA-1 next to BLAKE3, to match cloud copies by their provider hash.
const V2: &str = "ALTER TABLE file ADD COLUMN sha1 BLOB; CREATE INDEX file_sha1 ON file(sha1);";
/// v2 → v3: per-volume choice to catalog hidden files (default: no); scanned path per scan.
const V3: &str = "ALTER TABLE volume ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0; ALTER TABLE scan ADD COLUMN root TEXT;";
/// v3 → v4: covering hash index, so Browse can count copies of a whole volume quickly.
const V4: &str = "DROP INDEX file_hash; CREATE INDEX file_hash ON file(hash, state, volume_id);";
/// v4 → v5: tags, stored by content hash.
const V5: &str = "CREATE TABLE tag (name TEXT NOT NULL COLLATE NOCASE, hash BLOB NOT NULL, seen TEXT NOT NULL, PRIMARY KEY (name, hash)) WITHOUT ROWID;";

/// Where to rescan a volume: its last full scan's path, else its last scan's, else its mount point.
pub const RESCAN_ROOT: &str = "coalesce((SELECT root FROM scan s WHERE s.volume_id = v.id AND s.root IS NOT NULL
                                          ORDER BY length(s.prefix) = 0 DESC, s.id DESC LIMIT 1), v.last_mount, '')";

/// An XDG base dir. Inside Flatpak, the host's (Flatpak points XDG_* at ~/.var/app/…),
/// so the app and the CLI share one ledger and one policy.
pub fn xdg(var: &str, default: &str) -> PathBuf {
    let host = std::env::var_os("FLATPAK_ID").is_some();
    let var = if host { format!("HOST_{var}") } else { var.to_string() };
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(default))
}

pub fn default_path() -> PathBuf {
    let base = crate::store::xdg("XDG_DATA_HOME", ".local/share");
    base.join("plimsoll/ledger.db")
}

/// Run buffered writes in one short transaction. The write lock is held for
/// milliseconds instead of across hashing, so parallel scans take turns fairly.
pub fn flush(db: &Connection, writes: &mut Vec<(&'static str, Vec<rusqlite::types::Value>)>) -> Result<()> {
    if writes.is_empty() {
        return Ok(());
    }
    db.execute_batch("BEGIN IMMEDIATE")?;
    for (sql, args) in writes.drain(..) {
        db.prepare_cached(sql)?.execute(rusqlite::params_from_iter(args))?;
    }
    db.execute_batch("COMMIT")?;
    Ok(())
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut db = Connection::open(path).with_context(|| format!("cannot open ledger {}", path.display()))?;
    // Parallel scans of different drives (one process each) take turns writing;
    // a forget or end-of-scan cloud match can hold the lock well past the 5s default.
    db.busy_timeout(std::time::Duration::from_secs(600))?;
    // Take the write lock at BEGIN: a read-then-write transaction in WAL mode fails
    // at once, without waiting, if another process wrote in between.
    db.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
    let version = |db: &Connection| -> rusqlite::Result<i64> { db.query_row("PRAGMA user_version", [], |r| r.get(0)) };
    if version(&db)? == SCHEMA_VERSION {
        return Ok(db); // the usual case: no lock, so queries never wait behind a scan or forget
    }
    // Write lock, then read the version again, so two processes opening a fresh or
    // old ledger at once don't both try to create or upgrade the schema.
    db.execute_batch("BEGIN IMMEDIATE")?;
    let v = version(&db)?;
    match v {
        0 => db.execute_batch(&format!("{SCHEMA} PRAGMA user_version={SCHEMA_VERSION};"))?,
        1..SCHEMA_VERSION => {
            let steps = [V2, V3, V4, V5][v as usize - 1..].concat();
            db.execute_batch(&format!("{steps} PRAGMA user_version={SCHEMA_VERSION};"))?;
            if v < 2 {
                eprintln!("note: ledger upgraded; the next scan of each volume re-reads files once to add SHA-1");
            }
            if v < 3 {
                eprintln!("note: hidden files are now skipped; the next scan marks them gone. Keep them with scan --hidden");
            }
        }
        SCHEMA_VERSION => {}
        _ => {
            db.execute_batch("ROLLBACK")?;
            bail!("ledger {} has schema v{v}; this plimsoll understands v{SCHEMA_VERSION}", path.display())
        }
    }
    db.execute_batch("COMMIT")?;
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
    // Over a network mount we can't see the disk; the NAS agent's import knows it. Keep that.
    let dev = match existing {
        Some(old) if v.device_serial.starts_with("net:") => old,
        _ => dev,
    };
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

/// Merge another ledger (the NAS agent's) into this one. Per volume, the side with the
/// newer finished scan wins: its files and scan history replace ours.
/// Returns (label, files, imported) per volume in the bundle.
#[allow(clippy::type_complexity)] // one row of the bundle's volume list
pub fn import(db: &mut Connection, bundle: &Path) -> Result<Vec<(String, i64, bool)>> {
    anyhow::ensure!(bundle.is_file(), "no ledger at {}", bundle.display());
    // immutable: works on a read-only share and never touches the agent's WAL files.
    let p = bundle.canonicalize()?.display().to_string().replace('%', "%25").replace('?', "%3F").replace('#', "%23");
    let uri = format!("file:{p}?immutable=1");
    db.execute("ATTACH DATABASE ?1 AS b", [&uri])?;
    let r = (|| {
        let v: i64 = db.query_row("PRAGMA b.user_version", [], |r| r.get(0))?;
        // v2 bundles differ only in volume.hidden, which import doesn't read.
        anyhow::ensure!((2..=SCHEMA_VERSION).contains(&v), "{} has schema v{v}; this plimsoll understands v2–v{SCHEMA_VERSION}", bundle.display());
        let tx = db.transaction()?;
        let vols: Vec<(i64, String, String, String, String, Option<String>, String, Option<String>, Option<i64>)> = tx
            .prepare(
                "SELECT v.id, v.uuid, v.label, v.fstype, d.serial, d.location, v.kind, v.last_mount,
                        (SELECT max(finished) FROM b.scan s WHERE s.volume_id = v.id)
                 FROM b.volume v JOIN b.device d ON d.id = v.device_id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?
            .collect::<Result<_, _>>()?;
        let mut out = Vec::new();
        for (bid, uuid, label, fstype, serial, loc, kind, mount, b_last) in vols {
            let ours: Option<(i64, Option<i64>)> = tx
                .query_row(
                    "SELECT id, (SELECT max(finished) FROM scan s WHERE s.volume_id = v.id) FROM volume v WHERE uuid = ?1",
                    [&uuid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let files: i64 = tx.query_row("SELECT count(*) FROM b.file WHERE volume_id = ?1 AND state != 'gone'", [bid], |r| r.get(0))?;
            if b_last.is_none() || ours.is_some_and(|(_, last)| last >= b_last) {
                out.push((label, files, false));
                continue;
            }
            tx.execute("INSERT INTO device(serial, location) VALUES (?1, ?2) ON CONFLICT(serial) DO NOTHING", params![serial, loc])?;
            let dev: i64 = tx.query_row("SELECT id FROM device WHERE serial = ?1", [&serial], |r| r.get(0))?;
            let vid = match ours {
                Some((id, _)) => {
                    tx.execute("UPDATE volume SET device_id = ?2, fstype = ?3 WHERE id = ?1", params![id, dev, fstype])?;
                    tx.execute("DELETE FROM file WHERE volume_id = ?1", [id])?;
                    id
                }
                None => {
                    tx.execute(
                        "INSERT INTO volume(uuid, device_id, label, fstype, kind, last_mount) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![uuid, dev, label, fstype, kind, mount],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            let off: i64 = tx.query_row("SELECT coalesce(max(id), 0) FROM scan", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO scan(id, volume_id, prefix, started, finished, files, hashed, bytes_hashed, errors)
                 SELECT id + ?1, ?2, prefix, started, finished, files, hashed, bytes_hashed, errors FROM b.scan WHERE volume_id = ?3",
                params![off, vid, bid],
            )?;
            tx.execute(
                "INSERT INTO file(volume_id, path, size, mtime_ns, inode, hash, hashed_at, verified_at, seen_at, state, sha1)
                 SELECT ?2, path, size, mtime_ns, inode, hash, hashed_at, verified_at, seen_at + ?1, state, sha1
                 FROM b.file WHERE volume_id = ?3",
                params![off, vid, bid],
            )?;
            out.push((label, files, true));
        }
        match_cloud(&tx)?;
        tx.commit()?;
        Ok(out)
    })();
    db.execute("DETACH DATABASE b", [])?;
    r
}

/// Drop a volume and everything catalogued on it from the ledger; returns the number of
/// file rows removed. Nothing on the drive is touched. The disk's device row (and its
/// location) stays, so rescanning the same disk later picks its location back up.
pub fn forget(db: &mut Connection, volume_id: i64) -> Result<usize> {
    let tx = db.transaction()?;
    let files = tx.execute("DELETE FROM file WHERE volume_id = ?1", [volume_id])?;
    tx.execute("DELETE FROM scan WHERE volume_id = ?1", [volume_id])?;
    tx.execute("DELETE FROM volume WHERE id = ?1", [volume_id])?;
    tx.commit()?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    #[test]
    fn forget_drops_only_that_volume() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "{}
             INSERT INTO device(id, serial, location) VALUES (1, 'disk', 'home');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES (1, 'a', 1, 'A', 'ext4'), (2, 'b', 1, 'B', 'ext4');
             INSERT INTO scan(id, volume_id, prefix, started) VALUES (1, 1, x'', 0), (2, 2, x'', 0);
             INSERT INTO file(volume_id, path, size, mtime_ns, seen_at) VALUES (1, 'x', 1, 0, 1), (1, 'y', 1, 0, 1), (2, 'x', 1, 0, 2);",
            super::SCHEMA
        ))
        .unwrap();
        assert_eq!(super::forget(&mut db, 1).unwrap(), 2);
        let n = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n("SELECT count(*) FROM volume"), 1);
        assert_eq!(n("SELECT count(*) FROM scan"), 1);
        assert_eq!(n("SELECT count(*) FROM file"), 1);
        assert_eq!(n("SELECT count(*) FROM device WHERE location = 'home'"), 1);
    }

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

    #[test]
    fn import_takes_the_newer_side_per_volume() {
        let dir = std::env::temp_dir().join(format!("plimsoll-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fill = |path: &std::path::Path, finished: i64, file: &str| {
            let db = super::open(path).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO device(id, serial) VALUES (1, 'nas-disk');
                 INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES (1, 'share-uuid', 1, 'NAS', 'ext4');
                 INSERT INTO scan(id, volume_id, prefix, started, finished) VALUES (1, 1, x'', 0, {finished});
                 INSERT INTO file(volume_id, path, size, mtime_ns, hash, sha1, seen_at) VALUES (1, '{file}', 5, 0, x'01', x'02', 1);"
            ))
            .unwrap();
        };
        let bundle = dir.join("nas.db");
        fill(&bundle, 200, "new.jpg");
        let mut db = super::open(&dir.join("main.db")).unwrap();
        // Desktop saw the share over the network earlier, with an older scan and a net: device.
        db.execute_batch(
            "INSERT INTO device(id, serial) VALUES (7, 'net://nas/photos');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES (3, 'share-uuid', 7, 'Photos', 'cifs');
             INSERT INTO scan(id, volume_id, prefix, started, finished) VALUES (5, 3, x'', 0, 100);
             INSERT INTO file(volume_id, path, size, mtime_ns, seen_at) VALUES (3, 'old.jpg', 5, 0, 5);",
        )
        .unwrap();

        assert_eq!(super::import(&mut db, &bundle).unwrap(), [("NAS".to_string(), 1, true)]);
        let (path, seen, serial, label): (String, i64, String, String) = db
            .query_row(
                "SELECT CAST(f.path AS TEXT), f.seen_at, d.serial, v.label FROM file f JOIN volume v ON v.id = f.volume_id
                 JOIN device d ON d.id = v.device_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        // Bundle's files replace ours, its scan ids are remapped, the real disk wins, our label stays.
        assert_eq!((path.as_str(), seen, serial.as_str(), label.as_str()), ("new.jpg", 6, "nas-disk", "Photos"));
        // Importing again changes nothing: our copy of that scan is as new.
        assert!(!super::import(&mut db, &bundle).unwrap()[0].2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
