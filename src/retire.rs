//! "Can I wipe this volume?" — recount every file on it as if it were gone.
//!
//! Conservative by design: the answer is "safe" only when every file on the
//! volume still meets the policy using copies verified recently, the volume's
//! own catalog is fresh and complete, and nothing on it is unhashed.

use crate::accounting::{Policy, Req};
use crate::query::{human, lossy};
use crate::store::now;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::io::Write;

pub struct Opts {
    pub whole_disk: bool,
    /// Remaining copies must have been read back within this many days.
    pub max_age_days: u32,
    /// The retired volume must have a complete scan this recent.
    pub scan_age_days: u32,
    pub show_all: bool,
}

const SHOWN: usize = 20;
const DAY: i64 = 86_400;

struct Vol {
    device: i64,
    location: String,
    label: String,
}

/// A copy that would remain.
struct Copy {
    vol: i64,
    id: i64,
    verified_at: Option<i64>,
}

/// One piece of content on the volumes to wipe.
struct Content {
    /// The strictest rule over every path, including the ones about to be wiped.
    req: Req,
    /// The file here that stands for it in the report: lowest (volume, id).
    first: (i64, i64),
    path: Vec<u8>,
    size: u64,
    here: usize,
    rest: Vec<Copy>,
}

/// What stands in the way of wiping; all empty = safe.
#[derive(Default)]
pub struct Problems {
    /// What was checked, for the report.
    pub what: String,
    /// Files that would fall below policy, and how many of them would have no copy left.
    pub short: Vec<String>,
    pub gone: usize,
    pub stale: Vec<String>,
    pub unhashed: Vec<String>,
    /// Corrupt here and no good copy anywhere: wiping drops the last (damaged) bytes.
    pub lost: Vec<String>,
    pub stale_volumes: Vec<String>,
    pub bytes_short: u64,
}

impl Problems {
    pub fn safe(&self) -> bool {
        self.stale_volumes.is_empty() && self.short.is_empty() && self.stale.is_empty() && self.unhashed.is_empty() && self.lost.is_empty()
    }
}

/// (copies, places). Disks with no location set count as a place only if no copy has one.
fn count<'a>(copies: impl Iterator<Item = &'a Copy>, vols: &HashMap<i64, Vol>) -> (u32, u32) {
    let held: Vec<&Vol> = copies.map(|c| &vols[&c.vol]).collect();
    if held.is_empty() {
        return (0, 0);
    }
    let d: HashSet<i64> = held.iter().map(|v| v.device).collect();
    let l: HashSet<&str> = held.iter().map(|v| v.location.as_str()).filter(|l| !l.is_empty()).collect();
    (d.len() as u32, (l.len() as u32).max(1))
}

/// Prints `check`. Returns true when the volume (or disk) is safe to wipe.
pub fn retire(db: &Connection, policy: &Policy, vol_id: i64, o: &Opts, w: &mut dyn Write) -> Result<bool> {
    let p = check(db, policy, vol_id, o)?;
    report(&p, o, w)?;
    Ok(p.safe())
}

/// Everything that makes wiping the volume (or disk) unsafe.
pub fn check(db: &Connection, policy: &Policy, vol_id: i64, o: &Opts) -> Result<Problems> {
    check_with(db, policy, vol_id, o, 50_000)
}

/// Up to `max_lookups` pieces of content have their other copies looked up one by one; beyond
/// that, reading every other volume once is quicker.
fn check_with(db: &Connection, policy: &Policy, vol_id: i64, o: &Opts, max_lookups: usize) -> Result<Problems> {
    // One snapshot for all the reads below, even if a scan is writing meanwhile.
    let db = &db.unchecked_transaction()?;
    let (label, device): (String, i64) =
        db.query_row("SELECT label, device_id FROM volume WHERE id = ?1", [vol_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // Which volumes disappear.
    let targets: Vec<(i64, String)> = db
        .prepare("SELECT id, label FROM volume WHERE CASE WHEN ?2 THEN device_id = ?3 ELSE id = ?1 END ORDER BY label")?
        .query_map(params![vol_id, o.whole_disk, device], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let target_ids: HashSet<i64> = targets.iter().map(|t| t.0).collect();
    let in_targets = "f.volume_id IN (SELECT id FROM volume WHERE CASE WHEN ?2 THEN device_id = ?3 ELSE id = ?1 END)";
    let now = now();
    let mut p = Problems::default();

    // 1. Each retired volume needs a recent, complete, error-free scan of the whole volume.
    for (id, l) in &targets {
        let hidden: bool = db.query_row("SELECT hidden FROM volume WHERE id = ?1", [id], |r| r.get(0))?;
        if !hidden {
            // Skipped files aren't in the catalog, so nothing here could show they exist elsewhere.
            p.stale_volumes.push(format!("{l}: catalogued without hidden files; rescan it with --hidden (or tick Include hidden files)"));
        }
        let last: Option<(i64, i64)> = db
            .query_row(
                "SELECT finished, errors FROM scan WHERE volume_id = ?1 AND length(prefix) = 0 AND finished IS NOT NULL
                 ORDER BY finished DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match last {
            None => p.stale_volumes.push(format!("{l}: never fully scanned (only subfolders, or interrupted)")),
            Some((_, e)) if e > 0 => p.stale_volumes.push(format!("{l}: last full scan had {e} unreadable entries")),
            Some((t, _)) if now - t > o.scan_age_days as i64 * DAY => p.stale_volumes.push(format!(
                "{l}: last full scan {} days ago; files added since are unknown",
                (now - t) / DAY
            )),
            Some(_) => {}
        }
    }

    // Everything on the targets, good files grouped by content.
    let vols: HashMap<i64, Vol> = db
        .prepare("SELECT v.id, v.device_id, coalesce(d.location, ''), v.label FROM volume v JOIN device d ON d.id = v.device_id")?
        .query_map([], |r| Ok((r.get(0)?, Vol { device: r.get(1)?, location: r.get(2)?, label: r.get(3)? })))?
        .collect::<Result<_, _>>()?;
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut corrupt = Vec::new();
    let mut contents: HashMap<Vec<u8>, Content> = HashMap::new();
    let mut st = db.prepare(&format!(
        "SELECT f.volume_id, f.id, f.path, f.size, f.hash, f.state = 'ok' FROM file f WHERE {in_targets} AND f.state != 'gone'"
    ))?;
    let mut rows = st.query(params![vol_id, o.whole_disk, device])?;
    while let Some(r) = rows.next()? {
        let (at, size) = ((r.get(0)?, r.get(1)?), r.get::<_, i64>(3)? as u64);
        let path = r.get_ref(2)?.as_blob()?;
        let hash = r.get_ref(4)?.as_blob_or_null()?;
        if !r.get::<_, bool>(5)? {
            if size > 0 {
                corrupt.push((&vols[&at.0].label, path.to_vec(), hash.map(<[u8]>::to_vec)));
            }
            continue;
        }
        files += 1;
        bytes += size;
        let Some(hash) = hash.filter(|_| size > 0) else { continue };
        let req = policy.require(path);
        if let Some(c) = contents.get_mut(hash) {
            c.here += 1;
            c.req = c.req.max(req);
            if at < c.first {
                (c.first, c.path, c.size) = (at, path.to_vec(), size);
            }
        } else {
            contents.insert(hash.to_vec(), Content { req, first: at, path: path.to_vec(), size, here: 1, rest: Vec::new() });
        }
    }
    let what = if o.whole_disk { format!("whole disk of \"{label}\"") } else { format!("\"{label}\"") };
    let names: Vec<&str> = targets.iter().map(|t| t.1.as_str()).collect();
    p.what = format!("Retiring {what} ({}): {files} files, {}", names.join(", "), human(bytes));

    // 2. Unhashed files: their content is unknown, so they can't be shown to exist elsewhere.
    let mut st = db.prepare(&format!(
        "SELECT v.label, f.path FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE {in_targets} AND f.state = 'ok' AND f.hash IS NULL AND f.size > 0 ORDER BY v.label, f.path"
    ))?;
    let mut rows = st.query(params![vol_id, o.whole_disk, device])?;
    while let Some(r) = rows.next()? {
        let path: Vec<u8> = r.get(1)?;
        // Files the policy doesn't ask to keep (copies = 0) may go unhashed.
        if policy.require(&path).copies > 0 {
            p.unhashed.push(format!("{}:/{}", r.get::<_, String>(0)?, lossy(&path)));
        }
    }

    // 2b. Corrupt with no good copy anywhere. Already damaged, but maybe partly recoverable
    // (a read error can be one bad sector), so the drive is not safe to wipe yet.
    corrupt.sort();
    let mut good = db.prepare("SELECT 1 FROM file WHERE hash = ?1 AND state = 'ok'")?;
    for (label, path, hash) in &corrupt {
        if policy.require(path).copies > 0 && !good.exists([hash])? {
            p.lost.push(format!("{label}:/{}", lossy(path)));
        }
    }

    // 3. The good copies of that content that would remain, anywhere else.
    let add = |c: &mut Content, r: &rusqlite::Row| -> Result<()> {
        c.req = c.req.max(policy.require(r.get_ref(2)?.as_blob()?));
        c.rest.push(Copy { vol: r.get(0)?, id: r.get(1)?, verified_at: r.get(3)? });
        Ok(())
    };
    if contents.len() <= max_lookups {
        let mut st = db.prepare("SELECT volume_id, id, path, verified_at FROM file WHERE hash = ?1 AND state = 'ok'")?;
        for (hash, c) in &mut contents {
            let mut rows = st.query([hash])?;
            while let Some(r) = rows.next()? {
                if !target_ids.contains(&r.get(0)?) {
                    add(c, r)?;
                }
            }
        }
    } else {
        // Table order: through an index every row is a random read.
        let mut st = db.prepare("SELECT volume_id, id, path, verified_at, hash FROM file NOT INDEXED WHERE state = 'ok' AND hash IS NOT NULL")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            if !target_ids.contains(&r.get(0)?)
                && let Some(c) = contents.get_mut(r.get_ref(4)?.as_blob()?)
            {
                add(c, r)?;
            }
        }
    }

    let cutoff = now - o.max_age_days as i64 * DAY;
    let is_fresh = |c: &&Copy| c.verified_at.is_some_and(|t| t >= cutoff);
    let mut path_of = db.prepare("SELECT path FROM file WHERE id = ?1")?;
    for mut c in contents.into_values() {
        let meets = |(copies, places): (u32, u32)| copies >= c.req.copies && places >= c.req.locations;
        if meets(count(c.rest.iter().filter(is_fresh), &vols)) {
            continue;
        }
        let shown = format!("{}:/{}", vols[&c.first.0].label, lossy(&c.path));
        let extra = if c.here > 1 { format!(" (+{} more paths here)", c.here - 1) } else { String::new() };
        let (copies, places) = count(c.rest.iter(), &vols);
        if meets((copies, places)) {
            c.rest.sort_by_key(|r| (r.vol, r.id));
            let mut stale = Vec::new();
            for r in c.rest.iter().filter(|r| !is_fresh(r)).take(2) {
                let age = r.verified_at.map_or("never verified".into(), |t| format!("verified {} d ago", (now - t) / DAY));
                let path: Vec<u8> = path_of.query_row([r.id], |r| r.get(0))?;
                stale.push(format!("{}:/{} {age}", vols[&r.vol].label, lossy(&path)));
            }
            p.stale.push(format!("{shown}{extra}  — relies on {}", stale.join(", ")));
        } else {
            p.bytes_short += c.size;
            p.gone += (copies == 0) as usize;
            p.short.push(format!(
                "{shown}{extra}  {}  — {copies} of {} copies, {places} of {} places would remain",
                human(c.size),
                c.req.copies,
                c.req.locations
            ));
        }
    }
    p.short.sort();
    p.stale.sort();
    Ok(p)
}

pub fn report(p: &Problems, o: &Opts, w: &mut dyn Write) -> Result<()> {
    writeln!(w, "{}", p.what)?;
    let section = |w: &mut dyn Write, title: String, items: &[String]| -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        writeln!(w, "\n✗ {title}")?;
        let n = if o.show_all { items.len() } else { items.len().min(SHOWN) };
        for i in &items[..n] {
            writeln!(w, "  {i}")?;
        }
        if n < items.len() {
            writeln!(w, "  … and {} more (--all to list them)", items.len() - n)?;
        }
        Ok(())
    };
    let files = |n: usize| if n == 1 { "1 file".to_string() } else { format!("{n} files") };
    let are = |n: usize| if n == 1 { "is" } else { "are" };
    section(w, "Catalog not trustworthy enough:".into(), &p.stale_volumes)?;
    section(w, format!("{} ({}) would fall below policy:", files(p.short.len()), human(p.bytes_short)), &p.short)?;
    section(
        w,
        format!(
            "{} {} only safe thanks to copies not verified in {} days:",
            files(p.stale.len()),
            are(p.stale.len()),
            o.max_age_days
        ),
        &p.stale,
    )?;
    section(
        w,
        format!("{} {} not hashed yet (rescan first):", files(p.unhashed.len()), are(p.unhashed.len())),
        &p.unhashed,
    )?;
    section(
        w,
        format!(
            "{} {} corrupt with no good copy anywhere (recover what you can, or forget the drive's entry):",
            files(p.lost.len()),
            are(p.lost.len())
        ),
        &p.lost,
    )?;

    if p.safe() {
        writeln!(w, "\n✓ SAFE to wipe: every file keeps its required copies elsewhere, verified within {} days.", o.max_age_days)?;
    } else {
        writeln!(w, "\nNOT SAFE to wipe.")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: i64 = DAY;

    /// Devices: disk-a (partitions A1, A2), disk-b (B, offsite), disk-c (C).
    fn ledger() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::store::SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO device(id, serial, location) VALUES (1, 'disk-a', 'home'), (2, 'disk-b', 'offsite'), (3, 'disk-c', 'home');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES
               (1, 'u-a1', 1, 'A1', 'ext4'), (2, 'u-a2', 1, 'A2', 'ext4'), (3, 'u-b', 2, 'B', 'exfat'), (4, 'u-c', 3, 'C', 'ext4');
             UPDATE volume SET hidden = 1;",
        )
        .unwrap();
        let t = now();
        for v in 1..=4 {
            db.execute(
                "INSERT INTO scan(volume_id, prefix, started, finished) VALUES (?1, x'', ?2, ?2)",
                params![v, t - D],
            )
            .unwrap();
        }
        db
    }

    fn add(db: &Connection, vol: i64, path: &str, h: u8, verified_days_ago: i64) {
        db.execute(
            "INSERT INTO file(volume_id, path, size, mtime_ns, hash, verified_at, seen_at) VALUES (?1, ?2, 10, 0, ?3, ?4, 1)",
            params![vol, path.as_bytes(), vec![h; 32], now() - verified_days_ago * D],
        )
        .unwrap();
    }

    fn run(db: &Connection, vol: i64, whole_disk: bool, policy: &str) -> (bool, String) {
        let o = Opts { whole_disk, max_age_days: 180, scan_age_days: 7, show_all: true };
        let mut out = Vec::new();
        let policy = Policy::parse(policy).unwrap();
        let safe = retire(db, &policy, vol, &o, &mut out).unwrap();
        // Lookups and the full read must agree to the letter.
        let mut full = Vec::new();
        report(&check_with(db, &policy, vol, &o, 0).unwrap(), &o, &mut full).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, String::from_utf8(full).unwrap());
        (safe, out)
    }

    #[test]
    fn unique_file_blocks_retirement_and_is_listed() {
        let db = ledger();
        add(&db, 1, "Photos/a.jpg", 1, 1);
        add(&db, 3, "Backup/a.jpg", 1, 1);
        add(&db, 4, "Backup/a.jpg", 1, 1);
        let (safe, s) = run(&db, 1, false, "");
        assert!(safe, "a.jpg keeps 2 copies on B and C: {s}");

        add(&db, 1, "Only/unique.bin", 2, 1);
        let (safe, s) = run(&db, 1, false, "");
        assert!(!safe);
        assert!(s.contains("A1:/Only/unique.bin") && s.contains("0 of 2 copies"), "{s}");
        assert!(!s.contains("a.jpg"), "{s}");
    }

    #[test]
    fn corrupt_file_without_good_copy_blocks_retirement() {
        let db = ledger();
        add(&db, 1, "x", 1, 1);
        add(&db, 3, "x", 1, 1);
        add(&db, 4, "x", 1, 1);
        add(&db, 1, "rotten.jpg", 2, 1);
        db.execute("UPDATE file SET state = 'corrupt' WHERE path = CAST('rotten.jpg' AS BLOB)", []).unwrap();
        let (safe, s) = run(&db, 1, false, "");
        assert!(!safe && s.contains("A1:/rotten.jpg") && s.contains("no good copy anywhere"), "{s}");
        // A good copy elsewhere: the corrupt one here can go.
        add(&db, 3, "rotten.jpg", 2, 1);
        add(&db, 4, "rotten.jpg", 2, 1);
        assert!(run(&db, 1, false, "").0);
    }

    #[test]
    fn partition_vs_whole_disk() {
        let db = ledger();
        // Content on A1 + A2 (same disk) + B: retiring A1 alone leaves 2 devices; the whole disk leaves 1.
        add(&db, 1, "x", 1, 1);
        add(&db, 2, "x", 1, 1);
        add(&db, 3, "x", 1, 1);
        assert!(run(&db, 1, false, "").0);
        let (safe, s) = run(&db, 1, true, "");
        assert!(!safe && s.contains("A1, A2") && s.contains("1 of 2 copies"), "{s}");
    }

    #[test]
    fn stale_copies_are_not_trusted() {
        let db = ledger();
        add(&db, 1, "x", 1, 1);
        add(&db, 3, "x", 1, 1);
        add(&db, 4, "x", 1, 400);
        let (safe, s) = run(&db, 1, false, "");
        assert!(!safe && s.contains("C:/x verified 400 d ago"), "{s}");
    }

    #[test]
    fn policy_and_locations_apply() {
        let db = ledger();
        add(&db, 4, "Photos/x", 1, 1); // C (home)
        add(&db, 1, "Photos/x", 1, 1); // A1 (home)
        add(&db, 3, "Photos/x", 1, 1); // B (offsite)
        assert!(run(&db, 4, false, "default = { copies = 2, locations = 2 }").0);
        // Retiring the only offsite copy breaks the location rule.
        let (safe, s) = run(&db, 3, false, "default = { copies = 2, locations = 2 }");
        assert!(!safe && s.contains("1 of 2 places"), "{s}");
        // A disk with no location set is not a second place.
        db.execute("UPDATE device SET location = NULL WHERE id = 2", []).unwrap();
        assert!(!run(&db, 4, false, "default = { copies = 2, locations = 2 }").0);
        db.execute("UPDATE device SET location = 'offsite' WHERE id = 2", []).unwrap();
        // A rule on the path being wiped still counts (strictest path wins).
        let (safe, _) = run(&db, 4, false, "[[rule]]\nglob = \"Photos/**\"\ncopies = 3");
        assert!(!safe);
        // copies = 0 means nobody cares.
        add(&db, 4, "Cache/junk", 9, 1);
        let (safe, s) = run(&db, 4, false, "[[rule]]\nglob = \"Cache/**\"\ncopies = 0");
        assert!(safe, "{s}");
    }

    #[test]
    fn catalog_must_be_fresh_complete_and_hashed() {
        let db = ledger();
        add(&db, 1, "x", 1, 1);
        add(&db, 3, "x", 1, 1);
        add(&db, 4, "x", 1, 1);
        assert!(run(&db, 1, false, "").0);

        db.execute("UPDATE scan SET finished = ?1 WHERE volume_id = 1", [now() - 30 * D]).unwrap();
        let (safe, s) = run(&db, 1, false, "");
        assert!(!safe && s.contains("30 days ago"), "{s}");

        db.execute("UPDATE scan SET finished = ?1, errors = 2 WHERE volume_id = 1", [now()]).unwrap();
        assert!(run(&db, 1, false, "").1.contains("2 unreadable"));

        db.execute("UPDATE scan SET errors = 0, prefix = CAST('sub' AS BLOB) WHERE volume_id = 1", []).unwrap();
        assert!(run(&db, 1, false, "").1.contains("never fully scanned"));

        db.execute("UPDATE scan SET prefix = x'' WHERE volume_id = 1", []).unwrap();
        // Catalogued without hidden files: whatever was skipped can't be shown to exist elsewhere.
        db.execute("UPDATE volume SET hidden = 0 WHERE id = 1", []).unwrap();
        let (safe, s) = run(&db, 1, false, "");
        assert!(!safe && s.contains("without hidden files"), "{s}");
        db.execute("UPDATE volume SET hidden = 1 WHERE id = 1", []).unwrap();
        db.execute("INSERT INTO file(volume_id, path, size, mtime_ns, seen_at) VALUES (1, CAST('new' AS BLOB), 5, 0, 1)", [])
            .unwrap();
        let (safe, s) = run(&db, 1, false, "");
        assert!(!safe && s.contains("A1:/new"), "{s}");
        // Unless the policy doesn't ask to keep it.
        assert!(run(&db, 1, false, "[[rule]]\nglob = \"new\"\ncopies = 0").0);
    }
}
