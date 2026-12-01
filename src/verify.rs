//! Re-read files and compare with the recorded hash to catch silent corruption.
//!
//! Same size and mtime but a different hash means the bytes changed without
//! anyone writing to the file: bit rot. A changed mtime is an edit, not rot.

use crate::query::lossy;
use crate::scan::{Hashed, hash_file, mtime_ns, parallel};
use crate::store::now;
use crate::volume::Volume;
use anyhow::Result;
use rusqlite::{Connection, params};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const COMMIT_EVERY: Duration = Duration::from_secs(2);
const EIO: i32 = 5;

pub struct Opts {
    /// Stop starting new files after this long; the rest wait for the next run.
    pub budget: Option<Duration>,
    pub jobs: usize,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub verified: u64,
    pub bytes: u64,
    pub corrupt: u64,
    pub recovered: u64,
    pub edited: u64,
    pub missing: u64,
    pub errors: u64,
    pub left: u64,
    pub elapsed: Duration,
}

struct Cand {
    id: i64,
    abs: PathBuf,
    rel: Vec<u8>,
    size: i64,
    mtime_ns: i64,
    inode: Option<i64>,
    hash: Vec<u8>,
    was_corrupt: bool,
}

enum Outcome {
    OutOfTime,
    Missing,
    Same,
    Corrupt(String),
    Edited { size: i64, mtime: i64, hash: [u8; 32], sha1: [u8; 20] },
    Changing,
    Error(std::io::Error),
}

fn check(c: &Cand, coarse: bool, deadline: Option<Instant>) -> Outcome {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Outcome::OutOfTime;
    }
    let md = match std::fs::symlink_metadata(&c.abs) {
        Ok(md) if md.is_file() => md,
        Ok(_) => return Outcome::Missing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Outcome::Missing,
        Err(e) => return Outcome::Error(e),
    };
    let (size, mtime) = (md.len() as i64, mtime_ns(&md));
    let mt_same = if coarse { (mtime - c.mtime_ns).abs() < 2_000_000_000 } else { mtime == c.mtime_ns };
    let edited = size != c.size || !mt_same;
    match hash_file(&c.abs, size, mtime) {
        Hashed::Ok(h, s) if edited => Outcome::Edited { size, mtime, hash: h, sha1: s },
        Hashed::Ok(h, _) if h[..] == c.hash[..] => Outcome::Same,
        Hashed::Ok(..) => Outcome::Corrupt("content changed, but size and modification time did not".into()),
        Hashed::Changed(..) => Outcome::Changing,
        Hashed::Err(e) if e.raw_os_error() == Some(EIO) => {
            Outcome::Corrupt(format!("read error ({e}); check the drive's health, e.g. `smartctl -H`"))
        }
        Hashed::Err(e) if e.kind() == std::io::ErrorKind::NotFound => Outcome::Missing,
        Hashed::Err(e) => Outcome::Error(e),
    }
}

pub fn verify(
    db: &Connection,
    vol: &Volume,
    vol_id: i64,
    o: &Opts,
    mut progress: impl FnMut(&Stats),
    report: &mut dyn Write,
) -> Result<Stats> {
    let t0 = Instant::now();
    let deadline = o.budget.map(|b| t0 + b);
    let slash = [&vol.prefix[..], b"/"].concat();

    // Known-corrupt files first (did someone restore them?), then the least recently verified.
    // ponytail: loads every candidate row; page through by verified_at if catalogs reach ~10^8 files
    let mut st = db.prepare(
        "SELECT id, path, size, mtime_ns, inode, hash, state = 'corrupt' FROM file
         WHERE volume_id = ?1 AND hash IS NOT NULL AND state IN ('ok', 'corrupt')
           AND (length(?2) = 0 OR path = ?2 OR substr(path, 1, length(?3)) = ?3)
         ORDER BY state = 'corrupt' DESC, verified_at IS NOT NULL, verified_at",
    )?;
    let cands: Vec<Cand> = st
        .query_map(params![vol_id, vol.prefix, slash], |r| {
            let rel: Vec<u8> = r.get(1)?;
            let tail = if vol.prefix.is_empty() { &rel[..] } else { rel.get(slash.len()..).unwrap_or(&[]) };
            Ok(Cand {
                id: r.get(0)?,
                abs: vol.scan_root.join(OsStr::from_bytes(tail)),
                rel,
                size: r.get(2)?,
                mtime_ns: r.get(3)?,
                inode: r.get(4)?,
                hash: r.get(5)?,
                was_corrupt: r.get(6)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    drop(st);

    let coarse = vol.coarse_mtime();
    let mut s = Stats::default();
    type Bad = (String, String, Vec<u8>, i64, Option<i64>); // (path, why, hash, id, inode)
    let mut bad: Vec<Bad> = Vec::new();
    let mut recovered: Vec<String> = Vec::new();

    let mut writes = Vec::new();
    let mut last_commit = Instant::now();
    parallel(&cands, o.jobs, |c| check(c, coarse, deadline), |i, out| {
        let c = &cands[i];
        let t = now();
        match out {
            Outcome::OutOfTime => s.left += 1,
            Outcome::Missing => s.missing += 1,
            Outcome::Changing => {}
            Outcome::Error(e) => {
                eprintln!("\nwarning: {}: {e}", c.abs.display());
                s.errors += 1;
            }
            Outcome::Same => {
                writes.push(("UPDATE file SET verified_at = ?2, state = 'ok' WHERE id = ?1", vec![c.id.into(), t.into()]));
                s.verified += 1;
                s.bytes += c.size as u64;
                if c.was_corrupt {
                    s.recovered += 1;
                    recovered.push(lossy(&c.rel));
                }
            }
            Outcome::Corrupt(why) => {
                // Keep the recorded (good) hash: it is how the good copies are found.
                writes.push(("UPDATE file SET state = 'corrupt' WHERE id = ?1", vec![c.id.into()]));
                s.corrupt += 1;
                bad.push((lossy(&c.rel), why, c.hash.clone(), c.id, c.inode));
            }
            Outcome::Edited { size, mtime, hash, sha1 } => {
                writes.push((
                    "UPDATE file SET size = ?2, mtime_ns = ?3, hash = ?4, hashed_at = ?5, verified_at = ?5, state = 'ok',
                     sha1 = ?6 WHERE id = ?1",
                    vec![c.id.into(), size.into(), mtime.into(), hash.to_vec().into(), t.into(), sha1.to_vec().into()],
                ));
                s.edited += 1;
                s.bytes += size as u64;
            }
        }
        if last_commit.elapsed() >= COMMIT_EVERY {
            crate::store::flush(db, &mut writes)?;
            last_commit = Instant::now();
            s.elapsed = t0.elapsed();
            progress(&s);
        }
        Ok(())
    })?;
    crate::store::flush(db, &mut writes)?;
    s.elapsed = t0.elapsed();
    progress(&s);

    // Where a good copy lives. A hardlink on the same volume shares the bad bytes, so it doesn't count.
    bad.sort();
    let mut good = db.prepare(
        "SELECT v.label, f.path, CAST((?3 - f.verified_at) / 86400 AS INTEGER) FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE f.hash = ?1 AND f.state = 'ok' AND f.id != ?2
           AND NOT (f.volume_id = ?4 AND f.inode IS NOT NULL AND f.inode IS ?5)
         ORDER BY f.verified_at DESC LIMIT 3",
    )?;
    for (path, why, hash, id, inode) in &bad {
        writeln!(report, "✗ CORRUPT  {}:/{path}\n    {why}", vol.label)?;
        let copies: Vec<(String, Vec<u8>, Option<i64>)> = good
            .query_map(params![hash, id, now(), vol_id, inode], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        if copies.is_empty() {
            writeln!(report, "    no good copy in the ledger")?;
        }
        for (label, p, age) in copies {
            let age = age.map_or("never verified".into(), |d| format!("verified {d} d ago"));
            writeln!(report, "    good copy: {label}:/{} ({age})", lossy(&p))?;
        }
    }
    for p in &recovered {
        writeln!(report, "✓ RECOVERED  {}:/{p} matches its recorded hash again", vol.label)?;
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scan, store};
    use std::fs;
    use std::io::{Seek, SeekFrom};

    fn tempdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("plimsoll-verify-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn vol(root: &std::path::Path, uuid: &str, serial: &str, label: &str) -> Volume {
        Volume {
            uuid: uuid.into(),
            device_serial: serial.into(),
            label: label.into(),
            fstype: "ext4".into(),
            mount_point: root.into(),
            scan_root: root.into(),
            prefix: vec![],
            rotational: false,
        }
    }

    /// Overwrite one byte in place and put the old mtime back, like silent rot.
    fn rot(path: &std::path::Path) {
        let mtime = fs::metadata(path).unwrap().modified().unwrap();
        let mut f = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
        f.seek(SeekFrom::Start(3)).unwrap();
        f.write_all(b"X").unwrap();
        f.set_modified(mtime).unwrap();
    }

    fn run(db: &mut Connection, v: &Volume) -> (Stats, String) {
        let id = store::upsert_volume(db, v, false).unwrap();
        let mut out = Vec::new();
        let s = verify(db, v, id, &Opts { budget: None, jobs: 2 }, |_| {}, &mut out).unwrap();
        (s, String::from_utf8(out).unwrap())
    }

    fn state(db: &Connection, label: &str, path: &str) -> String {
        db.query_row(
            "SELECT f.state FROM file f JOIN volume v ON v.id = f.volume_id WHERE v.label = ?1 AND f.path = ?2",
            params![label, path.as_bytes()],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn detects_rot_names_good_copy_and_tells_edits_apart() {
        let base = tempdir("rot");
        let (a, b) = (base.join("a"), base.join("b"));
        for d in [&a, &b] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("photo.jpg"), b"original photo bytes").unwrap();
        }
        fs::write(a.join("notes.txt"), b"v1").unwrap();
        fs::write(a.join("alone.bin"), b"no other copy").unwrap();
        fs::hard_link(a.join("alone.bin"), a.join("alone-link.bin")).unwrap();
        let mut db = store::open(&base.join("ledger.db")).unwrap();
        let (va, vb) = (vol(&a, "ua", "disk-a", "A"), vol(&b, "ub", "disk-b", "B"));
        for v in [&va, &vb] {
            let id = store::upsert_volume(&db, v, false).unwrap();
            scan::scan(&mut db, v, id, &scan::Options { excludes: vec![], hidden: true, jobs: 1 }, |_| {}).unwrap();
        }

        let (s, out) = run(&mut db, &va);
        assert_eq!((s.verified, s.corrupt, s.edited), (4, 0, 0), "{out}");

        rot(&a.join("photo.jpg"));
        rot(&a.join("alone.bin"));
        std::thread::sleep(Duration::from_millis(10));
        fs::write(a.join("notes.txt"), b"v2, edited properly").unwrap();
        let (s, out) = run(&mut db, &va);
        // alone.bin and its hardlink share the rotten inode: 2 corrupt rows, and neither is the other's good copy.
        assert_eq!((s.corrupt, s.edited), (3, 1), "{out}");
        assert!(out.contains("✗ CORRUPT  A:/photo.jpg") && out.contains("good copy: B:/photo.jpg"), "{out}");
        let alone = out.split("A:/alone.bin").nth(1).unwrap();
        assert!(alone.trim_start().lines().nth(1).unwrap().contains("no good copy"), "{out}");
        assert_eq!(state(&db, "A", "photo.jpg"), "corrupt");
        assert_eq!(state(&db, "A", "notes.txt"), "ok");
        assert_eq!(state(&db, "B", "photo.jpg"), "ok");

        // Restore the good bytes (keeping mtime): the next run says recovered.
        let mtime = fs::metadata(a.join("photo.jpg")).unwrap().modified().unwrap();
        fs::write(a.join("photo.jpg"), b"original photo bytes").unwrap();
        fs::File::options().write(true).open(a.join("photo.jpg")).unwrap().set_modified(mtime).unwrap();
        let (s, out) = run(&mut db, &va);
        assert_eq!(s.recovered, 1, "{out}");
        assert!(out.contains("RECOVERED  A:/photo.jpg"));
        assert_eq!(state(&db, "A", "photo.jpg"), "ok");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn budget_leaves_work_for_next_time_oldest_first() {
        let base = tempdir("budget");
        let a = base.join("a");
        fs::create_dir_all(&a).unwrap();
        for i in 0..5 {
            fs::write(a.join(format!("f{i}")), format!("{i}")).unwrap();
        }
        let mut db = store::open(&base.join("ledger.db")).unwrap();
        let v = vol(&a, "ua", "disk-a", "A");
        let id = store::upsert_volume(&db, &v, false).unwrap();
        scan::scan(&mut db, &v, id, &scan::Options { excludes: vec![], hidden: true, jobs: 1 }, |_| {}).unwrap();
        db.execute("UPDATE file SET verified_at = 100 WHERE path = CAST('f3' AS BLOB)", []).unwrap();

        let mut out = Vec::new();
        let s = verify(&db, &v, id, &Opts { budget: Some(Duration::ZERO), jobs: 1 }, |_| {}, &mut out).unwrap();
        assert_eq!((s.verified, s.left), (0, 5));

        // The stalest file is first in line.
        let first: String = db
            .query_row(
                "SELECT CAST(path AS TEXT) FROM file ORDER BY state = 'corrupt' DESC, verified_at IS NOT NULL, verified_at LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(first, "f3");
        let _ = fs::remove_dir_all(&base);
    }
}
