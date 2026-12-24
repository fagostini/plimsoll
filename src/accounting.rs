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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
        if self.rules.is_empty() {
            return self.default; // called for every file: don't decode the path for nothing
        }
        let p = lossy(path);
        self.rules.iter().rev().find(|(g, _)| g.is_match(&p)).map_or(self.default, |&(_, r)| r)
    }

    /// The strictest requirement anywhere: anything meeting it can't be at risk.
    fn ceiling(&self) -> Req {
        self.rules.iter().fold(self.default, |a, &(_, r)| a.max(r))
    }
}

pub(crate) struct Row {
    pub hash: Option<Vec<u8>>,
    pub volume_id: i64,
    pub label: String,
    pub path: Vec<u8>,
    pub size: u64,
    pub copies: u32,
    pub locations: u32,
    pub corrupt: bool,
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
    let mut groups: BTreeMap<(String, String), Group> = BTreeMap::new();
    let mut listed: Vec<[String; 4]> = Vec::new();
    let mut unhashed = 0u64;
    let mut count = 0u64;
    below_policy(db, policy, |r, req| {
        if f.volume.is_some_and(|v| v != r.volume_id) || r.size < f.min_size {
            return;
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
    })?;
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

/// Calls `each` for every catalogued copy of content below policy (ordered by hash; unhashed
/// files count as single copies, and corrupt files with no good copy left come with `corrupt`).
pub(crate) fn below_policy(db: &Connection, policy: &Policy, mut each: impl FnMut(Row, Req)) -> Result<()> {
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

    let mut flush = |set: &mut Vec<Row>| {
        // All places a piece of content lives must meet the strictest rule among them.
        let req = set.iter().fold(Req { copies: 0, locations: 0 }, |a, r| a.max(policy.require(&r.path)));
        for r in set.drain(..) {
            if r.copies < req.copies || r.locations < req.locations {
                each(r, req);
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

    Ok(())
}

/// One catalogued copy of a file.
pub struct Copy {
    pub label: String,
    pub path: Vec<u8>,
    pub state: String,
    pub location: String,
    pub serial: String,
    pub verified: String,
}

pub struct Copies {
    /// Good copies first.
    pub rows: Vec<Copy>,
    pub copies: u32,
    pub places: u32,
    pub req: Req,
    /// Cloud files of the same size with a different provider hash: not copies, but worth knowing.
    pub near: Vec<String>,
}

impl Copies {
    pub fn meets(&self) -> bool {
        !self.rows.is_empty() && self.copies >= self.req.copies && self.places >= self.req.locations
    }
}

/// Every place `hash` lives, counted against the policy.
pub fn copies_of(db: &Connection, policy: &Policy, hash: &[u8]) -> Result<Copies> {
    let mut st = db.prepare(
        "SELECT v.label, f.path, f.state, d.id, coalesce(d.location, ''), d.serial,
                coalesce(datetime(f.verified_at, 'unixepoch', 'localtime'), 'never')
         FROM file f JOIN volume v ON v.id = f.volume_id JOIN device d ON d.id = v.device_id
         WHERE f.hash = ?1 ORDER BY f.state != 'ok', d.serial, v.label, f.path",
    )?;
    let mut found = st.query([hash])?;
    let mut rows = Vec::new();
    let mut devices = std::collections::HashSet::new();
    let mut locations = std::collections::HashSet::new();
    let mut req = Req { copies: 0, locations: 0 };
    while let Some(r) = found.next()? {
        let c = Copy { label: r.get(0)?, path: r.get(1)?, state: r.get(2)?, location: r.get(4)?, serial: r.get(5)?, verified: r.get(6)? };
        // Every path the content was ever at sets the requirement, even if no good copy is left there.
        req = req.max(policy.require(&c.path));
        if c.state == "ok" {
            devices.insert(r.get::<_, i64>(3)?);
            if !c.location.is_empty() {
                locations.insert(c.location.clone());
            }
        }
        rows.push(c);
    }
    let copies = devices.len() as u32;
    let places = if copies == 0 { 0 } else { (locations.len() as u32).max(1) };
    let mut near = db.prepare(
        "SELECT v.label, f.path FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE f.hash IS NULL AND f.sha1 IS NOT NULL AND f.state = 'ok'
           AND f.size = (SELECT size FROM file WHERE hash = ?1 LIMIT 1) ORDER BY 1, 2",
    )?;
    let near = near
        .query_map([hash], |r| Ok(format!("{}:/{}", r.get::<_, String>(0)?, lossy(&r.get::<_, Vec<u8>>(1)?))))?
        .collect::<Result<_, _>>()?;
    Ok(Copies { rows, copies, places, req, near })
}

/// Prints `copies_of`. Returns (copies, meets policy).
pub fn copies(db: &Connection, policy: &Policy, hash: &[u8], w: &mut dyn Write) -> Result<(u32, bool)> {
    let r = copies_of(db, policy, hash)?;
    if r.rows.is_empty() {
        writeln!(w, "No copies in the ledger.")?;
        return Ok((0, false));
    }
    let mut out = vec![["WHERE", "STATE", "LOCATION", "DEVICE", "VERIFIED"].map(String::from)];
    for c in &r.rows {
        let loc = if c.location.is_empty() { "-".to_string() } else { c.location.clone() };
        out.push([format!("{}:/{}", c.label, lossy(&c.path)), c.state.clone(), loc, c.serial.clone(), c.verified.clone()]);
    }
    crate::query::table(w, out.iter(), &[])?;
    let verdict = if r.meets() { "meets policy" } else { "BELOW POLICY" };
    writeln!(w, "\n{} of {} copies, {} of {} locations: {verdict}", r.copies, r.req.copies, r.places, r.req.locations)?;
    for n in &r.near {
        writeln!(w, "size match, different content (not counted): {n}")?;
    }
    Ok((r.copies, r.meets()))
}

/// Where whole copies of a folder live: another folder (any volume, any name) holding every
/// file of this one, same content at the same relative path. Extra files there don't matter.
/// Empty files are skipped: they can't be lost.
pub struct FolderCopies {
    pub files: u64,
    /// This folder first, then whole copies, then the most complete partial ones.
    pub list: Vec<FolderCopy>,
    /// Whole-folder copies and places.
    pub copies: u32,
    pub places: u32,
    /// Fewest (copies, places) of any single file.
    pub fewest: (u32, u32),
    pub below: u64,
    pub unhashed: u64,
}

pub struct FolderCopy {
    pub label: String,
    pub path: Vec<u8>,
    pub matched: u64,
    pub location: String,
    pub serial: String,
}

pub fn folder_copies_of(db: &Connection, policy: &Policy, vol: i64, dir: &[u8]) -> Result<FolderCopies> {
    let (lo, hi) = if dir.is_empty() { (Vec::new(), vec![0xff]) } else { ([dir, b"/"].concat(), [dir, b"0"].concat()) };
    let mut st = db.prepare(
        "SELECT path, hash FROM file WHERE volume_id = ?1 AND path >= ?2 AND path < ?3 AND state = 'ok' AND size > 0",
    )?;
    type Member = (Vec<u8>, Option<Vec<u8>>); // (path, hash)
    let members: Vec<Member> = st.query_map(params![vol, lo, hi], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    if members.is_empty() {
        return Ok(FolderCopies { files: 0, list: Vec::new(), copies: 0, places: 0, fewest: (0, 0), below: 0, unhashed: 0 });
    }
    // ponytail: one indexed query per file; fine for ~10^5 files, batch by hash if folders get bigger
    let mut others = db.prepare_cached(
        "SELECT f.volume_id, v.label, f.path, d.id, coalesce(d.location, ''), d.serial
         FROM file f JOIN volume v ON v.id = f.volume_id JOIN device d ON d.id = v.device_id
         WHERE f.hash = ?1 AND f.state = 'ok'",
    )?;
    type Place = (String, i64, String, String, u64); // (label, device, location, serial, matched files)
    let mut found: BTreeMap<(i64, Vec<u8>), Place> = BTreeMap::new(); // by (volume, prefix)
    let (mut fewest, mut unhashed, mut below) = ((u32::MAX, u32::MAX), 0u64, 0u64);
    for (path, hash) in &members {
        let rel = &path[lo.len()..];
        let Some(hash) = hash else {
            unhashed += 1;
            fewest = (fewest.0.min(1), fewest.1.min(1));
            let req = policy.require(path);
            below += (req.copies > 1 || req.locations > 1) as u64;
            continue;
        };
        let (mut devs, mut locs) = (std::collections::HashSet::new(), std::collections::HashSet::new());
        for r in others.query_map([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Vec<u8>>(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))? {
            let (v, label, p, dev, loc, serial): (i64, String, Vec<u8>, i64, String, String) = r?;
            devs.insert(dev);
            if !loc.is_empty() {
                locs.insert(loc.clone());
            }
            // Same relative path under some prefix: "<prefix>/<rel>", or just "<rel>" at a volume root.
            let prefix = if p == rel {
                Vec::new()
            } else if p.len() > rel.len() && p.ends_with(rel) && p[p.len() - rel.len() - 1] == b'/' {
                p[..p.len() - rel.len() - 1].to_vec()
            } else {
                continue;
            };
            found.entry((v, prefix)).or_insert((label, dev, loc, serial, 0)).4 += 1;
        }
        let (c, l) = (devs.len() as u32, (locs.len() as u32).max(1));
        fewest = (fewest.0.min(c), fewest.1.min(l));
        let req = policy.require(path);
        below += (c < req.copies || l < req.locations) as u64;
    }

    let n = members.len() as u64;
    let me = (vol, dir.to_vec());
    let mut list: Vec<_> = found.into_iter().collect();
    list.sort_by_key(|(k, x)| (*k != me, std::cmp::Reverse(x.4), x.0.clone()));
    let (mut devs, mut locs) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    for (_, (_, dev, loc, _, m)) in &list {
        if *m == n {
            devs.insert(*dev);
            if !loc.is_empty() {
                locs.insert(loc.clone());
            }
        }
    }
    // Unhashed files can't be matched anywhere, not even here.
    let copies = devs.len() as u32;
    let places = if copies == 0 { 0 } else { (locs.len() as u32).max(1) };
    let list = list
        .into_iter()
        .map(|((_, path), (label, _, location, serial, matched))| FolderCopy { label, path, matched, location, serial })
        .collect();
    Ok(FolderCopies { files: n, list, copies, places, fewest, below, unhashed })
}

/// Prints `folder_copies_of`. Returns (whole-folder copies, places).
pub fn folder_copies(db: &Connection, policy: &Policy, vol: i64, dir: &[u8], w: &mut dyn Write) -> Result<(u32, u32)> {
    let r = folder_copies_of(db, policy, vol, dir)?;
    let (n, fewest, below, unhashed) = (r.files, r.fewest, r.below, r.unhashed);
    if n == 0 {
        writeln!(w, "No files to copy in this folder.")?;
        return Ok((0, 0));
    }
    let mut out = vec![["WHERE", "FILES", "LOCATION", "DEVICE"].map(String::from)];
    let mut partial = 0;
    for f in &r.list {
        if f.matched < n {
            partial += 1;
            if partial > 10 {
                continue;
            }
        }
        let files = if f.matched == n { "all".to_string() } else { format!("{} of {n}", f.matched) };
        let loc = if f.location.is_empty() { "-".to_string() } else { f.location.clone() };
        out.push([format!("{}:/{}", f.label, lossy(&f.path)), files, loc, f.serial.clone()]);
    }
    crate::query::table(w, out.iter(), &[1])?;
    if partial > 10 {
        writeln!(w, "… and {} more partial copies", partial - 10)?;
    }
    let (c, l) = (r.copies, r.places);
    writeln!(w, "\nWhole folder: {c} copies, {l} locations (same files at the same paths)")?;
    writeln!(w, "File by file: every file has at least {} copies in {} locations", fewest.0, fewest.1)?;
    if below > 0 {
        writeln!(w, "{below} of {n} files are BELOW POLICY (see At risk)")?;
    } else {
        writeln!(w, "Every file meets policy")?;
    }
    if unhashed > 0 {
        writeln!(w, "{unhashed} files are not hashed yet; rescan to match them")?;
    }
    Ok((c, l))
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
    fn folder_copies_match_whole_trees() {
        let db = ledger();
        let p = Policy::parse("").unwrap();
        let run = |vol, dir: &[u8]| {
            let mut out = Vec::new();
            let r = folder_copies(&db, &p, vol, dir, &mut out).unwrap();
            (r, String::from_utf8(out).unwrap())
        };
        // A1:/Photos = wedding + raw; B:/Backup has only wedding (raw on B is corrupt).
        let ((c, _), s) = run(1, b"Photos");
        assert_eq!(c, 1, "{s}");
        assert!(s.lines().any(|l| l.starts_with("B:/Backup") && l.contains("1 of 2")), "{s}");
        assert!(s.contains("BELOW POLICY"), "{s}");
        // Copy raw into B:/Backup too: now a whole second copy on another disk.
        db.execute(
            "INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at) VALUES (3, ?1, 900, 0, ?2, 1)",
            params![b"Backup/raw.cr2".as_slice(), vec![4u8; 32]],
        )
        .unwrap();
        let ((c, l), s) = run(1, b"Photos");
        assert_eq!((c, l), (2, 1), "{s}");
        assert!(s.lines().any(|l| l.starts_with("B:/Backup") && l.contains("all")), "{s}");
        assert!(s.contains("Every file meets policy"), "{s}");
        // Docs: tax.pdf + its hardlink on one disk, no whole copy elsewhere (A2:/Old has tax.pdf only).
        let ((c, _), s) = run(1, b"Docs");
        assert_eq!(c, 1, "{s}");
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
