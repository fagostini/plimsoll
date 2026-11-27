//! Copy accounting: how many physical disks (and locations) hold each file,
//! and which files fall short of the policy.
//!
//! A copy is a distinct *device*, so hardlinks, duplicates on one volume and
//! partitions on one disk all count once. Files not yet hashed count as the
//! only copy of themselves: unknown is treated as unsafe. Likewise a disk with
//! no location set is never a place of its own: untagged copies count as one
//! place only when there is no tagged copy at all.

use crate::query::{human, lossy};
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobMatcher};
use rusqlite::{Connection, params};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Req {
    pub copies: u32,
    pub locations: u32,
}

impl Req {
    pub fn max(self, o: Req) -> Req {
        Req { copies: self.copies.max(o.copies), locations: self.locations.max(o.locations) }
    }
}

pub struct Policy {
    default: Req,
    rules: Vec<(GlobMatcher, Req)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)] // a typo like `copy = 3` must not silently do nothing
struct PolicyToml {
    default: Option<ReqToml>,
    #[serde(default)]
    rule: Vec<RuleToml>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReqToml {
    copies: Option<u32>,
    locations: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleToml {
    glob: String,
    copies: Option<u32>,
    locations: Option<u32>,
}

pub fn default_policy_path() -> PathBuf {
    let base = crate::store::xdg("XDG_CONFIG_HOME", ".config");
    base.join("plimsoll/policy.toml")
}

impl Policy {
    pub fn load(path: &Path) -> Result<Policy> {
        match std::fs::read_to_string(path) {
            Ok(s) => Policy::parse(&s).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Policy::parse(""),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn parse(s: &str) -> Result<Policy> {
        let t: PolicyToml = toml::from_str(s)?;
        let d = t.default.unwrap_or(ReqToml { copies: None, locations: None });
        let copies = d.copies.unwrap_or(2);
        let default = Req { copies, locations: d.locations.unwrap_or(1).min(copies) };
        let rules = t
            .rule
            .into_iter()
            .map(|r| {
                // '*' stays within one folder; '**' crosses folders.
                let g = GlobBuilder::new(r.glob.trim_start_matches('/')).literal_separator(true).build()?;
                let copies = r.copies.unwrap_or(default.copies);
                // N copies can't be in more than N places; so `copies = 0` also means no location needed.
                let req = Req { copies, locations: r.locations.unwrap_or(default.locations).min(copies) };
                Ok((g.compile_matcher(), req))
            })
            .collect::<Result<_>>()?;
        Ok(Policy { default, rules })
    }

    /// Last matching rule wins (so a later rule can relax an earlier one); no match → default.
    pub fn require(&self, path: &[u8]) -> Req {
        let p = lossy(path);
        self.rules.iter().rev().find(|(g, _)| g.is_match(&p)).map_or(self.default, |&(_, r)| r)
    }

    /// The strictest requirement anywhere: anything meeting it can't be at risk.
    fn ceiling(&self) -> Req {
        self.rules.iter().fold(self.default, |a, &(_, r)| a.max(r))
    }
}

struct Row {
    hash: Option<Vec<u8>>,
    volume_id: i64,
    label: String,
    path: Vec<u8>,
    size: u64,
    copies: u32,
    locations: u32,
    corrupt: bool,
}

#[derive(Default)]
struct Group {
    files: u64,
    bytes: u64,
    worst: Option<(u32, u32, Req)>, // (copies, locations, required) of the worst file
}

pub struct Filter {
    pub volume: Option<i64>,
    pub min_size: u64,
    pub list_files: bool,
}

/// Prints files below policy, grouped by folder (largest first). Returns how many.
pub fn at_risk(db: &Connection, policy: &Policy, f: &Filter, w: &mut dyn Write) -> Result<u64> {
    let ceil = policy.ceiling();
    // ponytail: pulls every under-copied row into memory; stream per volume if catalogs reach ~10^8 files
    let mut st = db.prepare(
        "WITH h AS (
           SELECT f.hash AS hash, count(DISTINCT v.device_id) AS copies,
                  max(count(DISTINCT nullif(d.location, '')), 1) AS locs
           FROM file f JOIN volume v ON v.id = f.volume_id JOIN device d ON d.id = v.device_id
           WHERE f.state = 'ok' AND f.hash IS NOT NULL AND f.size > 0
           GROUP BY f.hash HAVING copies < ?1 OR locs < ?2)
         SELECT h.hash, f.volume_id, v.label, f.path, f.size, h.copies, h.locs, 0
           FROM h JOIN file f ON f.hash = h.hash JOIN volume v ON v.id = f.volume_id
           WHERE f.state = 'ok'
         UNION ALL
         SELECT NULL, f.volume_id, v.label, f.path, f.size, 1, 1, 0
           FROM file f JOIN volume v ON v.id = f.volume_id
           WHERE f.state = 'ok' AND f.hash IS NULL AND f.size > 0
         UNION ALL
         -- Corrupt, and no good copy anywhere: the content is already lost here.
         SELECT f.hash, f.volume_id, v.label, f.path, f.size, 0, 0, 1
           FROM file f JOIN volume v ON v.id = f.volume_id
           WHERE f.state = 'corrupt' AND f.size > 0
             AND NOT EXISTS (SELECT 1 FROM file g WHERE g.hash = f.hash AND g.state = 'ok')
         ORDER BY 1",
    )?;
    let rows = st.query_map(params![ceil.copies, ceil.locations], |r| {
        Ok(Row {
            hash: r.get(0)?,
            volume_id: r.get(1)?,
            label: r.get(2)?,
            path: r.get(3)?,
            size: r.get::<_, i64>(4)? as u64,
            copies: r.get(5)?,
            locations: r.get(6)?,
            corrupt: r.get(7)?,
        })
    })?;

    let mut groups: BTreeMap<(String, String), Group> = BTreeMap::new();
    let mut listed: Vec<[String; 4]> = Vec::new();
    let mut unhashed = 0u64;
    let mut count = 0u64;
    let mut flush = |set: &mut Vec<Row>| {
        // All places a piece of content lives must meet the strictest rule among them.
        let req = set.iter().fold(Req { copies: 0, locations: 0 }, |a, r| a.max(policy.require(&r.path)));
        for r in set.drain(..) {
            if r.copies >= req.copies && r.locations >= req.locations {
                continue;
            }
            if f.volume.is_some_and(|v| v != r.volume_id) || r.size < f.min_size {
                continue;
            }
            count += 1;
            unhashed += r.hash.is_none() as u64;
            let path = lossy(&r.path);
            if f.list_files {
                listed.push([
                    format!("{}:/{path}{}", r.label, if r.corrupt { "  (corrupt)" } else { "" }),
                    human(r.size),
                    format!("{}/{}", r.copies, req.copies),
                    format!("{}/{}", r.locations, req.locations),
                ]);
            } else {
                let dir = path.rsplit_once('/').map_or("", |(d, _)| d).to_string();
                let g = groups.entry((r.label, dir)).or_default();
                g.files += 1;
                g.bytes += r.size;
                let mine = (r.copies, r.locations, req);
                g.worst = Some(g.worst.map_or(mine, |w| if (mine.0, mine.1) < (w.0, w.1) { mine } else { w }));
            }
        }
    };
    let mut set: Vec<Row> = Vec::new();
    for row in rows {
        let row = row?;
        if row.hash.is_none() || set.first().is_some_and(|s| s.hash != row.hash) {
            flush(&mut set);
        }
        let single = row.hash.is_none();
        set.push(row);
        if single {
            flush(&mut set);
        }
    }
    flush(&mut set);

    let head = ["AT RISK", "SIZE", "COPIES", "PLACES"].map(String::from);
    if f.list_files {
        listed.sort_by(|a, b| a[0].cmp(&b[0]));
        if !listed.is_empty() {
            crate::query::table(w, std::iter::once(&head).chain(&listed), &[1, 2, 3])?;
        }
    } else {
        let mut v: Vec<_> = groups.into_iter().collect();
        v.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(&b.0)));
        let rows: Vec<[String; 4]> = v
            .into_iter()
            .map(|((label, dir), g)| {
                let (c, l, req) = g.worst.expect("group has a file");
                let noun = if g.files == 1 { "file" } else { "files" };
                [
                    format!("{label}:/{dir}  ({} {noun})", g.files),
                    human(g.bytes),
                    format!("{c}/{}", req.copies),
                    format!("{l}/{}", req.locations),
                ]
            })
            .collect();
        if !rows.is_empty() {
            crate::query::table(w, std::iter::once(&head).chain(&rows), &[1, 2, 3])?;
        }
    }

    if count == 0 {
        writeln!(w, "Nothing at risk: every file meets the policy.")?;
    }
    if unhashed > 0 {
        writeln!(w, "\n{unhashed} of these are not hashed yet (or are cloud files with no scanned local twin) and count as single copies.")?;
    }
    // A catalog is a snapshot: say how old each one is.
    let mut st = db.prepare(
        "SELECT v.label, CAST(julianday('now') - julianday(max(s.finished), 'unixepoch') AS INTEGER)
         FROM volume v LEFT JOIN scan s ON s.volume_id = v.id GROUP BY v.id ORDER BY v.label",
    )?;
    let ages: Vec<String> = st
        .query_map([], |r| {
            let label: String = r.get(0)?;
            Ok(match r.get::<_, Option<i64>>(1)? {
                Some(d) => format!("{label} {d} d ago"),
                None => format!("{label} never"),
            })
        })?
        .collect::<Result<_, _>>()?;
    writeln!(w, "\nCatalogs last scanned: {}", ages.join(", "))?;
    Ok(count)
}

/// Every place `hash` lives, plus a summary against the policy. Returns (copies, meets policy).
pub fn copies(db: &Connection, policy: &Policy, hash: &[u8], w: &mut dyn Write) -> Result<(u32, bool)> {
    let mut st = db.prepare(
        "SELECT v.label, f.path, f.state, d.id, coalesce(d.location, ''), d.serial,
                coalesce(datetime(f.verified_at, 'unixepoch', 'localtime'), 'never')
         FROM file f JOIN volume v ON v.id = f.volume_id JOIN device d ON d.id = v.device_id
         WHERE f.hash = ?1 ORDER BY f.state != 'ok', d.serial, v.label, f.path",
    )?;
    let rows: Vec<(String, Vec<u8>, String, i64, String, String, String)> = st
        .query_map([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    if rows.is_empty() {
        writeln!(w, "No copies in the ledger.")?;
        return Ok((0, false));
    }
    let mut out = vec![["WHERE", "STATE", "LOCATION", "DEVICE", "VERIFIED"].map(String::from)];
    let mut devices = std::collections::HashSet::new();
    let mut locations = std::collections::HashSet::new();
    let mut req = Req { copies: 0, locations: 0 };
    for (label, path, state, dev, loc, serial, verified) in &rows {
        // Every path the content was ever at sets the requirement, even if no good copy is left there.
        req = req.max(policy.require(path));
        if state == "ok" {
            devices.insert(*dev);
            if !loc.is_empty() {
                locations.insert(loc.clone());
            }
        }
        let loc = if loc.is_empty() { "-".to_string() } else { loc.clone() };
        out.push([format!("{label}:/{}", lossy(path)), state.clone(), loc, serial.clone(), verified.clone()]);
    }
    crate::query::table(w, out.iter(), &[])?;
    let c = devices.len() as u32;
    let l = if c == 0 { 0 } else { (locations.len() as u32).max(1) };
    let verdict = if c >= req.copies && l >= req.locations { "meets policy" } else { "BELOW POLICY" };
    writeln!(w, "\n{c} of {} copies, {l} of {} locations: {verdict}", req.copies, req.locations)?;
    // Same size in the cloud but a different provider hash: not a copy, but worth knowing.
    let mut near = db.prepare(
        "SELECT v.label, f.path FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE f.hash IS NULL AND f.sha1 IS NOT NULL AND f.state = 'ok'
           AND f.size = (SELECT size FROM file WHERE hash = ?1 LIMIT 1) ORDER BY 1, 2",
    )?;
    for r in near.query_map([hash], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))? {
        let (label, path) = r?;
        writeln!(w, "size match, different content (not counted): {label}:/{}", lossy(&path))?;
    }
    Ok((c, verdict == "meets policy"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3 volumes on 2 devices: disk-a has two partitions (A1, A2), disk-b has B.
    fn ledger() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::store::SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO device(id, serial, location) VALUES (1, 'disk-a', 'home'), (2, 'disk-b', 'home');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES
               (1, 'u-a1', 1, 'A1', 'ext4'), (2, 'u-a2', 1, 'A2', 'ext4'), (3, 'u-b', 2, 'B', 'exfat');
             INSERT INTO scan(id, volume_id, prefix, started, finished) VALUES (1, 1, x'', 0, 0);",
        )
        .unwrap();
        // (volume, path, hash byte, size, state)
        for (v, p, h, size, state) in [
            (1, "Photos/wedding.jpg", 1, 100, "ok"), // on A1 and B → 2 copies
            (3, "Backup/wedding.jpg", 1, 100, "ok"),
            (1, "Docs/tax.pdf", 2, 50, "ok"), // A1 + hardlink on A1 + partition A2 → 1 copy
            (1, "Docs/tax-link.pdf", 2, 50, "ok"),
            (2, "Old/tax.pdf", 2, 50, "ok"),
            (3, "Music/song.flac", 3, 70, "ok"), // B, plus a gone copy on A1 → 1 copy
            (1, "Music/song.flac", 3, 70, "gone"),
            (1, "Photos/raw.cr2", 4, 900, "ok"), // A1 + corrupt copy on B → 1 copy
            (3, "Photos/raw.cr2", 4, 900, "corrupt"),
            (1, "empty.txt", 5, 0, "ok"), // empty files can't be lost
        ] {
            db.execute(
                "INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at, state) VALUES (?1, ?2, ?3, 0, ?4, 1, ?5)",
                params![v, p.as_bytes(), size, vec![h as u8; 32], state],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at) VALUES (3, ?1, 10, 0, NULL, 1)",
            [b"Inbox/new.bin".as_slice()],
        )
        .unwrap();
        db
    }

    fn report(db: &Connection, policy: &str, f: Filter) -> (u64, String) {
        let mut out = Vec::new();
        let n = at_risk(db, &Policy::parse(policy).unwrap(), &f, &mut out).unwrap();
        (n, String::from_utf8(out).unwrap())
    }
    fn all_files() -> Filter {
        Filter { volume: None, min_size: 0, list_files: true }
    }

    #[test]
    fn only_corrupt_copies_are_below_policy() {
        let db = ledger();
        db.execute("UPDATE file SET state = 'corrupt' WHERE hash = ?1", [vec![4u8; 32]]).unwrap();
        let mut out = Vec::new();
        let (c, ok) = copies(&db, &Policy::parse("").unwrap(), &[4; 32], &mut out).unwrap();
        assert_eq!((c, ok), (0, false), "{}", String::from_utf8_lossy(&out));
        // No location anywhere still makes one place.
        let (_, ok) = copies(&db, &Policy::parse("").unwrap(), &[1; 32], &mut Vec::new()).unwrap();
        assert!(ok);
    }

    #[test]
    fn copies_count_devices_not_paths_or_partitions() {
        let db = ledger();
        let p = Policy::parse("").unwrap();
        let n = |h: u8| copies(&db, &p, &[h; 32], &mut Vec::new()).unwrap().0;
        assert_eq!(n(1), 2, "two disks");
        assert_eq!(n(2), 1, "hardlink + second partition of the same disk");
        assert_eq!(n(3), 1, "gone copies don't count");
        assert_eq!(n(4), 1, "corrupt copies don't count");
        assert_eq!(n(9), 0);
    }

    #[test]
    fn at_risk_with_default_policy() {
        let db = ledger();
        let (n, s) = report(&db, "", all_files());
        // tax ×3 rows, song, raw, new.bin (unhashed). Not wedding, not empty.txt.
        assert_eq!(n, 6, "{s}");
        assert!(!s.contains("wedding") && !s.contains("empty.txt"), "{s}");
        assert!(s.contains("A2:/Old/tax.pdf"), "{s}");
        assert!(s.contains("B:/Inbox/new.bin") && s.contains("not hashed yet"), "{s}");
    }

    #[test]
    fn rules_last_match_wins_and_strictest_path_applies() {
        let db = ledger();
        let (_, s) = report(&db, "default = { copies = 1 }\n[[rule]]\nglob = \"Photos/**\"\ncopies = 3", all_files());
        // wedding.jpg lives at Photos/ on A1 and Backup/ on B: the Photos rule covers both rows.
        assert!(s.contains("A1:/Photos/wedding.jpg") && s.contains("B:/Backup/wedding.jpg"), "{s}");
        assert!(!s.contains("tax"), "{s}");

        let relaxed = "[[rule]]\nglob = \"Docs/**\"\ncopies = 3\n[[rule]]\nglob = \"Docs/tax*\"\ncopies = 1";
        let (_, s) = report(&db, relaxed, all_files());
        // Docs/tax.pdf relaxed to 1, but the same content at Old/tax.pdf still needs the default 2.
        assert!(s.contains("A1:/Docs/tax.pdf"), "{s}");

        let ignore_music = "[[rule]]\nglob = \"Music/**\"\ncopies = 0";
        assert!(!report(&db, ignore_music, all_files()).1.contains("song"));
    }

    #[test]
    fn locations_need_distinct_places() {
        let db = ledger();
        let (_, s) = report(&db, "default = { copies = 2, locations = 2 }", all_files());
        assert!(s.contains("wedding"), "both disks are at 'home': {s}");
        // No location set is unknown, not a second place.
        db.execute("UPDATE device SET location = NULL WHERE id = 2", []).unwrap();
        assert!(report(&db, "default = { copies = 2, locations = 2 }", all_files()).1.contains("wedding"));
        db.execute("UPDATE device SET location = 'offsite' WHERE id = 2", []).unwrap();
        assert!(!report(&db, "default = { copies = 2, locations = 2 }", all_files()).1.contains("wedding"));
    }

    #[test]
    fn filters_and_grouping() {
        let db = ledger();
        let (n, _) = report(&db, "", Filter { volume: Some(3), min_size: 0, list_files: true });
        assert_eq!(n, 2, "song + new.bin are on B");
        let (n, _) = report(&db, "", Filter { volume: None, min_size: 100, list_files: true });
        assert_eq!(n, 1, "only raw.cr2 is >= 100 B");
        let (_, s) = report(&db, "", Filter { volume: None, min_size: 0, list_files: false });
        let first = s.lines().nth(1).unwrap();
        assert!(first.starts_with("A1:/Photos  (1 file)"), "largest folder first: {s}");
        assert!(s.contains("A1:/Docs  (2 files)"), "{s}");
    }

    #[test]
    fn corrupt_file_without_good_copy_is_at_risk() {
        let db = ledger();
        // raw.cr2 has an ok copy on A1 and a corrupt one on B; make A1's corrupt too.
        db.execute("UPDATE file SET state = 'corrupt' WHERE path = CAST('Photos/raw.cr2' AS BLOB)", []).unwrap();
        let (_, s) = report(&db, "", all_files());
        assert!(s.contains("A1:/Photos/raw.cr2  (corrupt)") && s.contains("B:/Photos/raw.cr2  (corrupt)"), "{s}");
        assert!(s.contains("0/2"), "{s}");
    }

    #[test]
    fn locations_never_exceed_copies() {
        let p = Policy::parse("default = { copies = 2, locations = 5 }\n[[rule]]\nglob = \"tmp/**\"\ncopies = 0").unwrap();
        assert_eq!(p.require(b"x"), Req { copies: 2, locations: 2 });
        assert_eq!(p.require(b"tmp/a"), Req { copies: 0, locations: 0 });
    }

    #[test]
    fn policy_rejects_typos() {
        assert!(Policy::parse("[[rule]]\nglob = \"x\"\ncopy = 3").is_err());
        assert!(Policy::parse("defualt = { copies = 3 }").is_err());
    }
}
