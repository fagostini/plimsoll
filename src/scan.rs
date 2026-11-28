//! Incremental, resumable scan of one volume (or a subtree of it).
//!
//! Every batch is committed as it goes, so Ctrl-C loses at most the last
//! couple of seconds; a rerun skips everything already hashed.

use crate::store::now;
use crate::volume::{MARKER, Volume};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const DEFAULT_EXCLUDES: &[&str] = &[
    ".cache",
    "node_modules",
    ".Trash-*",
    "$RECYCLE.BIN",
    "System Volume Information",
    "lost+found",
    MARKER,
    ".plimsoll-ledger.db*", // NAS agent's ledger, kept in the share it catalogues
];

/// Files looked up per transaction during the walk.
const CHUNK: usize = 1000;
/// Commit hash results at least this often, so Ctrl-C loses little work.
const COMMIT_EVERY: Duration = Duration::from_secs(2);

pub struct Options {
    pub excludes: Vec<String>,
    /// Catalog dot-files and dot-folders too.
    pub hidden: bool,
    pub jobs: usize,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub files: u64,
    pub hashed: u64,
    pub bytes_hashed: u64,
    pub errors: u64,
    pub gone: u64,
    pub elapsed: Duration,
}

struct Entry {
    abs: PathBuf,
    rel: Vec<u8>,
    size: i64,
    mtime_ns: i64,
    inode: Option<i64>,
}

pub enum Hashed {
    /// BLAKE3 (identity), SHA-1 (to match cloud copies, whose providers only report SHA-1/MD5).
    Ok([u8; 32], [u8; 20]),
    /// File changed while being read (new size, new mtime); retry later.
    Changed(i64, i64),
    Err(std::io::Error),
}

pub fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.mtime().saturating_mul(1_000_000_000).saturating_add(md.mtime_nsec())
}

/// Hash a file, then re-stat it: if it changed while being read, the hash is meaningless.
pub fn hash_file(path: &Path, size: i64, mtime: i64) -> Hashed {
    let run = || -> std::io::Result<Hashed> {
        let f = File::open(path)?;
        let (mut h, mut s) = (blake3::Hasher::new(), <sha1::Sha1 as sha1::Digest>::new());
        let mut r = std::io::BufReader::with_capacity(1 << 20, &f);
        loop {
            let buf = std::io::BufRead::fill_buf(&mut r)?;
            if buf.is_empty() {
                break;
            }
            h.update(buf);
            sha1::Digest::update(&mut s, buf);
            let n = buf.len();
            std::io::BufRead::consume(&mut r, n);
        }
        let md = f.metadata()?;
        if md.len() as i64 != size || mtime_ns(&md) != mtime {
            return Ok(Hashed::Changed(md.len() as i64, mtime_ns(&md)));
        }
        Ok(Hashed::Ok(*h.finalize().as_bytes(), sha1::Digest::finalize(s).into()))
    };
    run().unwrap_or_else(Hashed::Err)
}

/// Run `work` on every item with `jobs` threads; `done` gets results on the
/// calling thread (which owns the database), in completion order.
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    jobs: usize,
    work: impl Fn(&T) -> R + Sync,
    mut done: impl FnMut(usize, R) -> Result<()>,
) -> Result<()> {
    let next = AtomicUsize::new(0);
    let (send, recv) = mpsc::channel();
    std::thread::scope(|s| {
        for _ in 0..jobs.max(1) {
            let (send, next, work) = (send.clone(), &next, &work);
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    if send.send((i, work(item))).is_err() {
                        break; // receiver bailed out with an error
                    }
                }
            });
        }
        drop(send);
        for (i, r) in recv {
            done(i, r)?;
        }
        Ok(())
    })
}

pub fn scan(
    db: &mut Connection,
    vol: &Volume,
    vol_id: i64,
    opts: &Options,
    mut progress: impl FnMut(&Stats),
) -> Result<Stats> {
    let t0 = Instant::now();
    let _lock = warn_if_concurrent(db);
    db.execute(
        "INSERT INTO scan(volume_id, prefix, started, root) VALUES (?1, ?2, ?3, ?4)",
        params![vol_id, vol.prefix, now(), vol.scan_root.to_string_lossy()],
    )?;
    let scan_id = db.last_insert_rowid();

    let mut ov = ignore::overrides::OverrideBuilder::new(&vol.scan_root);
    for pat in DEFAULT_EXCLUDES.iter().copied().chain(opts.excludes.iter().map(String::as_str)) {
        ov.add(&format!("!{pat}"))?;
    }
    let walker = ignore::WalkBuilder::new(&vol.scan_root)
        .standard_filters(false) // no .gitignore semantics
        .hidden(!opts.hidden)
        .overrides(ov.build()?)
        .same_file_system(true)
        .follow_links(false)
        .build();

    let mut st = Stats::default();
    let mut walk_errors = 0u64;
    let mut batch = Vec::with_capacity(CHUNK);
    for item in walker {
        let entry = match item {
            Ok(e) => e,
            Err(err) => {
                eprintln!("\nwarning: {err}");
                walk_errors += 1;
                continue;
            }
        };
        let md = match entry.metadata() {
            Ok(md) if md.is_file() => md,
            Ok(_) => continue, // dirs, symlinks, devices, sockets
            Err(err) => {
                eprintln!("\nwarning: {}: {err}", entry.path().display());
                walk_errors += 1;
                continue;
            }
        };
        let tail = entry.path().strip_prefix(&vol.scan_root)?.as_os_str().as_bytes();
        let rel = match (vol.prefix.is_empty(), tail.is_empty()) {
            (true, _) => tail.to_vec(),
            (false, true) => vol.prefix.clone(),
            (false, false) => [&vol.prefix[..], b"/", tail].concat(),
        };
        batch.push(Entry {
            abs: entry.into_path(),
            rel,
            size: md.len() as i64,
            mtime_ns: mtime_ns(&md),
            inode: vol.stable_inodes().then_some(md.ino() as i64),
        });
        if batch.len() == CHUNK {
            process(db, vol, vol_id, scan_id, opts.jobs, std::mem::take(&mut batch), &mut st, &mut progress, t0)?;
        }
    }
    process(db, vol, vol_id, scan_id, opts.jobs, batch, &mut st, &mut progress, t0)?;
    st.errors += walk_errors;

    // Only a complete walk may conclude that files are gone. An unreadable
    // directory would otherwise make everything under it look deleted.
    if walk_errors == 0 {
        let slash = [&vol.prefix[..], b"/"].concat();
        st.gone = db.execute(
            "UPDATE file SET state='gone' WHERE volume_id=?1 AND seen_at<?2 AND state!='gone'
             AND (length(?3)=0 OR path=?3 OR substr(path, 1, length(?4))=?4)",
            params![vol_id, scan_id, vol.prefix, slash],
        )? as u64;
    } else {
        eprintln!("\nwarning: {walk_errors} unreadable entries; not marking missing files as gone this time");
    }
    crate::store::match_cloud(db)?;
    st.elapsed = t0.elapsed();
    db.execute(
        "UPDATE scan SET finished=?2, files=?3, hashed=?4, bytes_hashed=?5, errors=?6 WHERE id=?1",
        params![scan_id, now(), st.files as i64, st.hashed as i64, st.bytes_hashed as i64, st.errors as i64],
    )?;
    Ok(st)
}

/// Holds `<ledger>.scan-lock` for the scan; if another scan already holds it, say so.
/// ponytail: only the first scan holds the lock, so a third scan started after
/// the first finishes won't warn; a lock per scan if that ever matters.
fn warn_if_concurrent(db: &Connection) -> Option<File> {
    let lock = File::create(format!("{}.scan-lock", db.path().filter(|p| !p.is_empty())?)).ok()?;
    match lock.try_lock() {
        Ok(()) => Some(lock),
        Err(_) => {
            eprintln!(
                "warning: another scan is already running on this ledger. Fine for drives on \
                 separate USB buses; drives sharing a bus or hub (see `lsusb -t`) split its \
                 bandwidth, and two partitions of one disk are slower in parallel than in turn"
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process(
    db: &mut Connection,
    vol: &Volume,
    vol_id: i64,
    scan_id: i64,
    jobs: usize,
    batch: Vec<Entry>,
    st: &mut Stats,
    progress: &mut impl FnMut(&Stats),
    t0: Instant,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let coarse = vol.coarse_mtime();
    let mut changed = Vec::new();
    {
        let tx = db.transaction()?;
        {
            let mut get = tx.prepare_cached(
                "SELECT id, size, mtime_ns, inode, hash IS NOT NULL AND sha1 IS NOT NULL FROM file WHERE volume_id=?1 AND path=?2",
            )?;
            let mut touch = tx.prepare_cached(
                // max(): two scans of one volume at once must not move seen_at back, or the newer
                // scan's gone pass would mark files it saw as gone.
                "UPDATE file SET seen_at=max(seen_at, ?2), state=CASE state WHEN 'gone' THEN 'ok' ELSE state END WHERE id=?1",
            )?;
            for e in batch {
                st.files += 1;
                let row: Option<(i64, i64, i64, Option<i64>, bool)> = get
                    .query_row(params![vol_id, e.rel], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                    .optional()?;
                let same = row.as_ref().is_some_and(|&(_, size, mt, ino, hashed)| {
                    let mt_same = if coarse { (mt - e.mtime_ns).abs() < 2_000_000_000 } else { mt == e.mtime_ns };
                    // No inode now (network mount of a share the NAS agent catalogued): don't compare.
                    hashed && size == e.size && mt_same && (e.inode.is_none() || ino == e.inode)
                });
                match row {
                    Some((id, ..)) if same => {
                        touch.execute(params![id, scan_id])?;
                    }
                    _ => changed.push(e),
                }
            }
        }
        tx.commit()?;
    }
    if changed.is_empty() {
        progress(st);
        return Ok(());
    }

    let upsert_sql = "INSERT INTO file(volume_id, path, size, mtime_ns, inode, hash, hashed_at, verified_at, seen_at, state, sha1)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, 'ok', ?9)
         ON CONFLICT(volume_id, path) DO UPDATE SET size=excluded.size, mtime_ns=excluded.mtime_ns,
           inode=excluded.inode, hash=excluded.hash, hashed_at=excluded.hashed_at,
           verified_at=excluded.verified_at, seen_at=max(seen_at, excluded.seen_at), state='ok', sha1=excluded.sha1";
    let db: &Connection = db;
    let mut writes = Vec::new();
    let mut last_commit = Instant::now();
    parallel(&changed, jobs, |e| hash_file(&e.abs, e.size, e.mtime_ns), |i, res| {
        let e = &changed[i];
        let (size, mt, hash, sha1) = match res {
            Hashed::Ok(h, s) => {
                st.hashed += 1;
                st.bytes_hashed += e.size as u64;
                (e.size, e.mtime_ns, Some(h.to_vec()), Some(s.to_vec()))
            }
            Hashed::Changed(size, mt) => {
                eprintln!("\nnote: {} changed while reading; will hash next scan", e.abs.display());
                (size, mt, None, None)
            }
            Hashed::Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()), // deleted mid-scan
            Hashed::Err(err) => {
                eprintln!("\nwarning: {}: {err}", e.abs.display());
                st.errors += 1;
                (e.size, e.mtime_ns, None, None)
            }
        };
        let hashed_at = hash.as_ref().map(|_| now());
        writes.push((
            upsert_sql,
            vec![vol_id.into(), e.rel.clone().into(), size.into(), mt.into(), e.inode.into(), hash.into(), hashed_at.into(), scan_id.into(), sha1.into()],
        ));
        if last_commit.elapsed() >= COMMIT_EVERY {
            crate::store::flush(db, &mut writes)?;
            last_commit = Instant::now();
            st.elapsed = t0.elapsed();
            progress(st);
        }
        Ok(())
    })?;
    crate::store::flush(db, &mut writes)?;
    st.elapsed = t0.elapsed();
    progress(st);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir(name: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("plimsoll-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn vol(root: &std::path::Path, prefix: &str) -> Volume {
        Volume {
            uuid: "test-uuid".into(),
            device_serial: "test-disk".into(),
            label: "test".into(),
            fstype: "ext4".into(),
            mount_point: root.into(),
            scan_root: if prefix.is_empty() { root.into() } else { root.join(prefix) },
            prefix: prefix.as_bytes().to_vec(),
            rotational: false,
        }
    }

    fn run(db: &mut Connection, v: &Volume) -> Stats {
        let id = store::upsert_volume(db, v, false).unwrap();
        scan(db, v, id, &Options { excludes: vec!["*.tmp".into()], hidden: true, jobs: 3 }, |_| {}).unwrap()
    }

    fn state(db: &Connection, path: &str) -> Option<(String, Option<Vec<u8>>)> {
        db.query_row("SELECT state, hash FROM file WHERE path=?1", [path.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .unwrap()
    }

    #[test]
    fn older_concurrent_scan_never_moves_seen_at_back() {
        let t = tempdir("seen");
        let root = &t.0;
        fs::write(root.join("a"), "x").unwrap();
        let mut db = store::open(&root.join("ledger.db")).unwrap();
        let v = vol(root, "");
        run(&mut db, &v);
        // Older scan 2 and newer scan 3 of one volume overlap: 3 sees `a` first, then 2 does.
        db.execute_batch("INSERT INTO scan(id, volume_id, prefix, started) VALUES (2, 1, x'', 0), (3, 1, x'', 0)").unwrap();
        db.execute("UPDATE file SET seen_at = 3 WHERE path = CAST('a' AS BLOB)", []).unwrap();
        let mut st = Stats::default();
        let e = Entry { abs: root.join("a"), rel: b"a".to_vec(), size: 1, mtime_ns: mtime_ns(&fs::metadata(root.join("a")).unwrap()), inode: None };
        process(&mut db, &v, 1, 2, 1, vec![e], &mut st, &mut |_| {}, Instant::now()).unwrap();
        let seen: i64 = db.query_row("SELECT seen_at FROM file WHERE path = CAST('a' AS BLOB)", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, 3, "scan 3's gone pass would otherwise mark `a` gone");
    }

    #[test]
    fn hidden_files_opt_in() {
        let t = tempdir("hidden");
        let root = &t.0;
        for p in ["a.txt", ".dot", ".cfg/x"] {
            let p = root.join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        let mut db = store::open(&root.join("ledger.db")).unwrap();
        let v = vol(root, "");
        let id = store::upsert_volume(&db, &v, false).unwrap();
        let mut go = |hidden| scan(&mut db, &v, id, &Options { excludes: vec!["ledger.db*".into()], hidden, jobs: 1 }, |_| {}).unwrap();
        assert_eq!(go(true).files, 3);
        let s = go(false);
        assert_eq!((s.files, s.gone), (1, 2));
        assert_eq!(go(true).files, 3);
        assert_eq!(state(&db, ".cfg/x").unwrap().0, "ok");
    }

    #[test]
    fn incremental_scan_lifecycle() {
        let t = tempdir("life");
        let root = &t.0;
        let w = |p: &str, s: &str| {
            let p = root.join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, s).unwrap();
        };
        w("a.txt", "alpha");
        w("b.txt", "bravo");
        w("sub/c.txt", "charlie");
        w(".hidden", "kept");
        w(".cache/x", "excluded by default");
        w("node_modules/y/z", "excluded by default");
        w("junk.tmp", "excluded by option");
        let mut db = store::open(&root.join("ledger.db")).unwrap();
        let v = vol(root, "");

        // First scan hashes everything that isn't excluded (the db files live in root too).
        let s = run(&mut db, &v);
        let ledger_files = s.files - 4;
        assert_eq!(s.hashed, s.files);
        assert_eq!(state(&db, "sub/c.txt").unwrap().1.unwrap(), blake3::hash(b"charlie").as_bytes());
        assert!(state(&db, ".hidden").is_some());
        assert!(state(&db, ".cache/x").is_none() && state(&db, "node_modules/y/z").is_none());
        assert!(state(&db, "junk.tmp").is_none());

        // Unchanged rescan hashes nothing (except the ledger's own files, which change).
        let s = run(&mut db, &v);
        assert_eq!(s.files, 4 + ledger_files);
        assert!(s.hashed <= ledger_files, "rehashed unchanged files: {s:?}");

        // Edit one, delete one.
        w("a.txt", "alpha, edited");
        fs::remove_file(root.join("b.txt")).unwrap();
        let s = run(&mut db, &v);
        assert!(s.hashed >= 1 && s.hashed <= 1 + ledger_files);
        assert_eq!(s.gone, 1);
        assert_eq!(state(&db, "a.txt").unwrap().1.unwrap(), blake3::hash(b"alpha, edited").as_bytes());
        assert_eq!(state(&db, "b.txt").unwrap().0, "gone");

        // A subtree scan must not mark files outside it as gone.
        let s = run(&mut db, &vol(root, "sub"));
        assert_eq!((s.files, s.hashed, s.gone), (1, 0, 0));
        assert_eq!(state(&db, "a.txt").unwrap().0, "ok");

        // The deleted file comes back.
        w("b.txt", "bravo");
        run(&mut db, &v);
        assert_eq!(state(&db, "b.txt").unwrap().0, "ok");
    }

    #[test]
    fn interrupted_scan_resumes_without_rehashing() {
        let t = tempdir("resume");
        let data = t.0.join("data");
        fs::create_dir_all(&data).unwrap();
        for i in 0..50 {
            fs::write(data.join(format!("f{i}")), format!("file {i}")).unwrap();
        }
        let mut db = store::open(&t.0.join("ledger.db")).unwrap();
        let v = vol(&data, "");
        let id = store::upsert_volume(&db, &v, false).unwrap();

        // Simulate Ctrl-C: the progress callback panics after the first commit.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan(&mut db, &v, id, &Options { excludes: vec![], hidden: false, jobs: 1 }, |_| panic!("interrupted")).unwrap();
        }));
        assert!(r.is_err());
        let done: i64 = db.query_row("SELECT count(*) FROM file WHERE hash IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(done, 50, "committed batch survives the interruption");
        let unfinished: i64 = db.query_row("SELECT count(*) FROM scan WHERE finished IS NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(unfinished, 1);

        let s = run(&mut db, &v);
        assert_eq!((s.files, s.hashed, s.gone), (50, 0, 0));
    }
}
