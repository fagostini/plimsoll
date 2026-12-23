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
use std::collections::HashSet;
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

struct Row {
    on_target: bool,
    device: i64,
    location: String,
    label: String,
    path: Vec<u8>,
    size: u64,
    verified_at: Option<i64>,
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
fn count(rows: &[&Row]) -> (u32, u32) {
    let d: HashSet<i64> = rows.iter().map(|r| r.device).collect();
    let l: HashSet<&str> = rows.iter().map(|r| r.location.as_str()).filter(|l| !l.is_empty()).collect();
    let places = if rows.is_empty() { 0 } else { (l.len() as u32).max(1) };
    (d.len() as u32, places)
}

/// Prints `check`. Returns true when the volume (or disk) is safe to wipe.
pub fn retire(db: &Connection, policy: &Policy, vol_id: i64, o: &Opts, w: &mut dyn Write) -> Result<bool> {
    let p = check(db, policy, vol_id, o)?;
    report(&p, o, w)?;
    Ok(p.safe())
}

/// Everything that makes wiping the volume (or disk) unsafe.
pub fn check(db: &Connection, policy: &Policy, vol_id: i64, o: &Opts) -> Result<Problems> {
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

    let (files, bytes): (i64, i64) = db.query_row(
        &format!("SELECT count(*), coalesce(sum(size), 0) FROM file f WHERE {in_targets} AND f.state = 'ok'"),
        params![vol_id, o.whole_disk, device],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let what = if o.whole_disk { format!("whole disk of \"{label}\"") } else { format!("\"{label}\"") };
    let names: Vec<&str> = targets.iter().map(|t| t.1.as_str()).collect();
    p.what = format!("Retiring {what} ({}): {files} files, {}", names.join(", "), human(bytes as u64));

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
    let mut st = db.prepare(&format!(
        "SELECT v.label, f.path FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE {in_targets} AND f.state = 'corrupt' AND f.size > 0
           AND NOT EXISTS (SELECT 1 FROM file g WHERE g.hash = f.hash AND g.state = 'ok')
         ORDER BY v.label, f.path"
    ))?;
    let mut rows = st.query(params![vol_id, o.whole_disk, device])?;
    while let Some(r) = rows.next()? {
        let path: Vec<u8> = r.get(1)?;
        if policy.require(&path).copies > 0 {
            p.lost.push(format!("{}:/{}", r.get::<_, String>(0)?, lossy(&path)));
        }
    }

    // 3. Every piece of content on the targets, with all of its ok copies anywhere.
    let mut st = db.prepare(&format!(
        "WITH x AS (SELECT DISTINCT f.hash FROM file f
                    WHERE {in_targets} AND f.state = 'ok' AND f.size > 0 AND f.hash IS NOT NULL)
         SELECT f.hash, f.volume_id, v.device_id, coalesce(d.location, ''), v.label, f.path, f.size, f.verified_at
         FROM x JOIN file f ON f.hash = x.hash JOIN volume v ON v.id = f.volume_id JOIN device d ON d.id = v.device_id
         WHERE f.state = 'ok' ORDER BY f.hash"
    ))?;
    let mut rows = st.query(params![vol_id, o.whole_disk, device])?;
    let cutoff = now - o.max_age_days as i64 * DAY;
    let mut set: Vec<Row> = Vec::new();
    let mut cur: Option<Vec<u8>> = None;
    let mut judge = |set: &mut Vec<Row>| {
        if set.is_empty() {
            return;
        }
        // The strictest rule over every path, including the ones about to be wiped.
        let req = set.iter().fold(Req { copies: 0, locations: 0 }, |a, r| a.max(policy.require(&r.path)));
        let rest: Vec<&Row> = set.iter().filter(|r| !r.on_target).collect();
        let fresh: Vec<&Row> = rest.iter().copied().filter(|r| r.verified_at.is_some_and(|t| t >= cutoff)).collect();
        let meets = |(c, l): (u32, u32)| c >= req.copies && l >= req.locations;
        let here: Vec<&Row> = set.iter().filter(|r| r.on_target).collect();
        let first = here[0];
        let shown = format!("{}:/{}", first.label, lossy(&first.path));
        let extra = if here.len() > 1 { format!(" (+{} more paths here)", here.len() - 1) } else { String::new() };
        if meets(count(&fresh)) {
            // fine
        } else if meets(count(&rest)) {
            let stale: Vec<String> = rest
                .iter()
                .filter(|r| !r.verified_at.is_some_and(|t| t >= cutoff))
                .take(2)
                .map(|r| {
                    let age = r.verified_at.map_or("never verified".into(), |t| format!("verified {} d ago", (now - t) / DAY));
                    format!("{}:/{} {age}", r.label, lossy(&r.path))
                })
                .collect();
            p.stale.push(format!("{shown}{extra}  — relies on {}", stale.join(", ")));
        } else {
            let (c, l) = count(&rest);
            p.bytes_short += first.size;
            p.gone += (c == 0) as usize;
            p.short.push(format!(
                "{shown}{extra}  {}  — {c} of {} copies, {l} of {} places would remain",
                human(first.size),
                req.copies,
                req.locations
            ));
        }
        set.clear();
    };
    while let Some(r) = rows.next()? {
        let hash: Vec<u8> = r.get(0)?;
        if cur.as_ref() != Some(&hash) {
            judge(&mut set);
            cur = Some(hash);
        }
        let vid: i64 = r.get(1)?;
        set.push(Row {
            on_target: target_ids.contains(&vid),
            device: r.get(2)?,
            location: r.get(3)?,
            label: r.get(4)?,
            path: r.get(5)?,
            size: r.get::<_, i64>(6)? as u64,
            verified_at: r.get(7)?,
        });
    }
    judge(&mut set);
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
        let safe = retire(db, &Policy::parse(policy).unwrap(), vol, &o, &mut out).unwrap();
        (safe, String::from_utf8(out).unwrap())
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
