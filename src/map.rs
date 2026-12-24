//! The copy map: every distinct file once, in one folder tree over all drives, with which
//! volumes hold it. Built in one pass over the ledger, then browsed from memory.
//!
//! A file kept under different paths is filed under its path on the volume with the most
//! files. Copies, places and the policy count as in `accounting`; empty files are left out.
//! "What if I wipe this?" here only recounts copies: `retire` alone can say a drive is safe.

use crate::accounting::{Policy, Req};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};

pub struct Vol {
    pub id: i64,
    pub label: String,
    pub device: i64,
    pub location: String,
    pub files: u64,
    pub bytes: u64,
}

/// Files in one folder that share a fate: same volumes, same requirement.
struct Group {
    dir: Vec<u8>,
    on: u32, // index into `sets`
    req: Req,
    corrupt: bool, // `on` holds only corrupt copies: nothing good is left
    files: u64,
    bytes: u64,
}

pub struct Map {
    pub vols: Vec<Vol>,
    sets: Vec<Vec<u16>>, // indexes into `vols`
    groups: Vec<Group>,
}

/// One child folder, or (empty name) the files directly in the folder itself.
#[derive(Default, Clone)]
pub struct Row {
    pub name: Vec<u8>,
    pub files: u64,
    pub bytes: u64,
    /// Fewest copies and places among its files.
    pub copies: u32,
    pub places: u32,
    pub below: u64,
    pub corrupt: u64,
    /// Per volume, in `Map::vols` order.
    pub cells: Vec<Cell>,
}

#[derive(Default, Clone, Copy)]
pub struct Cell {
    pub files: u64,
    /// Files here and on no other volume (a second partition of the same disk is another
    /// volume, though not another copy).
    pub only: u64,
    /// Files here that are below policy.
    pub below: u64,
    pub corrupt: u64,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Totals {
    pub files: u64,
    pub below: u64,
    /// Below policy with a single copy.
    pub once: u64,
    pub corrupt: u64,
}

struct Entry {
    ok: u32,
    bad: u32,
    dir: u32,
    vol: u16, // whose path `dir` is
    req: Req,
    size: u64,
}

/// Interned volume sets, so each file costs an index instead of a list.
struct Sets {
    all: Vec<Vec<u16>>,
    ids: HashMap<Vec<u16>, u32>,
    step: HashMap<(u32, u16), u32>,
}

impl Sets {
    fn with(&mut self, set: u32, v: u16) -> u32 {
        if let Some(&s) = self.step.get(&(set, v)) {
            return s;
        }
        let mut s = self.all[set as usize].clone();
        if let Err(i) = s.binary_search(&v) {
            s.insert(i, v);
        }
        let id = *self.ids.entry(s.clone()).or_insert_with(|| {
            self.all.push(s);
            self.all.len() as u32 - 1
        });
        self.step.insert((set, v), id);
        id
    }
}

impl Map {
    pub fn build(db: &Connection, policy: &Policy) -> Result<Map> {
        let mut vols: Vec<Vol> = db
            .prepare(
                "SELECT v.id, v.label, v.device_id, coalesce(d.location, '') FROM volume v
                 JOIN device d ON d.id = v.device_id ORDER BY d.serial, v.label",
            )?
            .query_map([], |r| {
                Ok(Vol { id: r.get(0)?, label: r.get(1)?, device: r.get(2)?, location: r.get(3)?, files: 0, bytes: 0 })
            })?
            .collect::<Result<_, _>>()?;
        let index: HashMap<i64, u16> = vols.iter().enumerate().map(|(i, v)| (v.id, i as u16)).collect();
        // Biggest volume first: its paths name the folders.
        let mut rank = vec![0i64; vols.len()];
        for r in db
            .prepare("SELECT volume_id, count(*) FROM file GROUP BY volume_id")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        {
            let (id, n) = r?;
            if let Some(&i) = index.get(&id) {
                rank[i as usize] = n;
            }
        }

        let mut sets = Sets { all: vec![vec![]], ids: HashMap::from([(vec![], 0)]), step: HashMap::new() };
        let mut dirs: Vec<Vec<u8>> = Vec::new();
        let mut dir_ids: HashMap<Vec<u8>, u32> = HashMap::new();
        // Half a BLAKE3 hash (128 bits) is still collision-free in practice, and halves the memory.
        let mut by_hash: HashMap<[u8; 16], Entry> = HashMap::new();
        let mut entries: Vec<Entry> = Vec::new(); // unhashed: each its own content
        // Table order, not hash order: through the index every row is a random read (4x slower).
        let mut st = db.prepare("SELECT volume_id, path, size, hash, state FROM file NOT INDEXED WHERE state != 'gone'")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let Some(&v) = index.get(&r.get(0)?) else { continue }; // volume added since the list was read
            let path = r.get_ref(1)?.as_blob()?;
            let size = r.get::<_, i64>(2)? as u64;
            vols[v as usize].files += 1;
            vols[v as usize].bytes += size;
            if size == 0 {
                continue; // nothing to lose
            }
            let ok = r.get_ref(4)?.as_str()? == "ok";
            let parent = path.iter().rposition(|&c| c == b'/').map_or(&path[..0], |i| &path[..i]);
            let dir = match dir_ids.get(parent) {
                Some(&d) => d,
                None => {
                    dirs.push(parent.to_vec());
                    dir_ids.insert(parent.to_vec(), dirs.len() as u32 - 1);
                    dirs.len() as u32 - 1
                }
            };
            let single = sets.with(0, v);
            let new = Entry {
                ok: if ok { single } else { 0 },
                bad: if ok { 0 } else { single },
                dir,
                vol: v,
                req: policy.require(path),
                size,
            };
            let Some(key) = r.get_ref(3)?.as_blob_or_null()?.and_then(|h| h.first_chunk::<16>()) else {
                entries.push(new);
                continue;
            };
            let Some(e) = by_hash.get_mut(key) else {
                by_hash.insert(*key, new);
                continue;
            };
            if !ok {
                e.bad = sets.with(e.bad, v);
                if e.ok != 0 {
                    continue; // a good copy exists: only its path and rule count
                }
            } else if e.ok == 0 {
                *e = Entry { bad: e.bad, ..new }; // first good copy
                continue;
            } else {
                e.ok = sets.with(e.ok, v);
            }
            e.req = e.req.max(new.req);
            let order = |v: u16, d: u32| (std::cmp::Reverse(rank[v as usize]), v, &dirs[d as usize]);
            if order(v, dir) < order(e.vol, e.dir) {
                (e.vol, e.dir) = (v, dir);
            }
        }

        let mut merged: HashMap<(u32, u32, Req, bool), (u64, u64)> = HashMap::new();
        for e in entries.into_iter().chain(by_hash.into_values()) {
            let corrupt = e.ok == 0;
            let g = merged.entry((e.dir, if corrupt { e.bad } else { e.ok }, e.req, corrupt)).or_default();
            g.0 += 1;
            g.1 += e.size;
        }
        let groups = merged
            .into_iter()
            .map(|((dir, on, req, corrupt), (files, bytes))| Group { dir: dirs[dir as usize].clone(), on, req, corrupt, files, bytes })
            .collect();
        Ok(Map { vols, sets: sets.all, groups })
    }

    /// (copies, places) left in a group once the volumes in `wiped` are gone.
    fn count(&self, g: &Group, wiped: &[i64]) -> (u32, u32) {
        if g.corrupt {
            return (0, 0);
        }
        let left = || self.sets[g.on as usize].iter().map(|&i| &self.vols[i as usize]).filter(|v| !wiped.contains(&v.id));
        let devices: HashSet<i64> = left().map(|v| v.device).collect();
        let places: HashSet<&str> = left().map(|v| v.location.as_str()).filter(|l| !l.is_empty()).collect();
        (devices.len() as u32, if devices.is_empty() { 0 } else { (places.len() as u32).max(1) })
    }

    /// Children of `dir` ("" = the root) as they would be without the volumes in `wiped`,
    /// counting only files that `keep(copies, places, below policy)` accepts.
    pub fn rows(&self, dir: &[u8], wiped: &[i64], keep: impl Fn(u32, u32, bool) -> bool) -> Vec<Row> {
        let mut out: BTreeMap<&[u8], Row> = BTreeMap::new();
        for g in &self.groups {
            let name: &[u8] = if g.dir == dir {
                b""
            } else {
                let rest = if dir.is_empty() {
                    &g.dir[..]
                } else {
                    match g.dir.strip_prefix(dir).and_then(|r| r.strip_prefix(b"/")) {
                        Some(r) => r,
                        None => continue,
                    }
                };
                rest.split(|&c| c == b'/').next().unwrap_or(rest)
            };
            let (copies, places) = self.count(g, wiped);
            let below = copies < g.req.copies || places < g.req.locations;
            if !keep(copies, places, below) {
                continue;
            }
            let row = out.entry(name).or_insert_with(|| Row {
                name: name.to_vec(),
                copies: u32::MAX,
                places: u32::MAX,
                cells: vec![Cell::default(); self.vols.len()],
                ..Row::default()
            });
            let n = |yes: bool| if yes { g.files } else { 0 };
            row.files += g.files;
            row.bytes += g.bytes;
            row.copies = row.copies.min(copies);
            row.places = row.places.min(places);
            row.below += n(below);
            row.corrupt += n(g.corrupt);
            let on = &self.sets[g.on as usize];
            let alone = !g.corrupt && on.iter().filter(|&&i| !wiped.contains(&self.vols[i as usize].id)).count() == 1;
            for &i in on {
                let c = &mut row.cells[i as usize];
                c.files += g.files;
                c.only += n(alone);
                c.below += n(below);
                c.corrupt += n(g.corrupt);
            }
        }
        out.into_values().collect()
    }

    pub fn totals(&self) -> Totals {
        let mut t = Totals::default();
        for g in &self.groups {
            let (copies, places) = self.count(g, &[]);
            t.files += g.files;
            if copies < g.req.copies || places < g.req.locations {
                t.below += g.files;
                t.once += if copies == 1 { g.files } else { 0 };
                t.corrupt += if g.corrupt { g.files } else { 0 };
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    /// Archive (3 files + a corrupt one) at home, Backup at home, Offsite at the parents'.
    fn map(policy: &str) -> Map {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::store::SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO device(id, serial, location) VALUES (1, 'a', 'home'), (2, 'b', 'home'), (3, 'c', 'parents');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES
               (1, 'u1', 1, 'Archive', 'ext4'), (2, 'u2', 2, 'Backup', 'ext4'), (3, 'u3', 3, 'Offsite', 'ext4');
             INSERT INTO scan(id, volume_id, prefix, started) VALUES (1, 1, x'', 0);",
        )
        .unwrap();
        for (v, p, h, size, state) in [
            (3, "2020/a.jpg", 1, 10, "ok"), // first seen under another path than on Archive
            (1, "Photos/2020/a.jpg", 1, 10, "ok"),
            (2, "Photos/2020/a.jpg", 1, 10, "ok"),
            (1, "Photos/2023/b.jpg", 2, 20, "ok"), // only on Archive
            (1, "Photos/2023/b-again.jpg", 2, 20, "ok"),
            (1, "Photos/2023/gone.jpg", 6, 20, "gone"),
            (2, "Docs/bad.pdf", 3, 30, "corrupt"), // no good copy
            (2, "Docs/half.pdf", 4, 40, "corrupt"), // a good one on Archive, under another name
            (1, "top.pdf", 4, 40, "ok"),
            (1, "Photos/empty", 5, 0, "ok"),
        ] {
            db.execute(
                "INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at, state) VALUES (?1, ?2, ?3, 0, ?4, 1, ?5)",
                params![v, p.as_bytes(), size, vec![h as u8; 32], state],
            )
            .unwrap();
        }
        db.execute("INSERT INTO file(volume_id, path, size, mtime_ns, seen_at) VALUES (3, ?1, 5, 0, 1)", [b"new.bin".as_slice()]).unwrap();
        Map::build(&db, &Policy::parse(policy).unwrap()).unwrap()
    }

    fn names(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| crate::query::lossy(&r.name)).collect()
    }

    #[test]
    fn each_file_appears_once_in_one_tree() {
        let m = map("");
        let root = m.rows(b"", &[], |_, _, _| true);
        assert_eq!(names(&root), ["", "Docs", "Photos"], "Offsite's 2020/ is filed under Archive's path");
        assert_eq!((root[2].files, root[2].copies, root[2].below), (2, 1, 1));
        let photos = m.rows(b"Photos", &[], |_, _, _| true);
        assert_eq!(names(&photos), ["2020", "2023"]);
        assert_eq!((photos[0].copies, photos[0].places), (3, 2));
        assert_eq!(photos[0].cells.iter().map(|c| c.files).collect::<Vec<_>>(), [1, 1, 1]);
        assert_eq!((photos[1].cells[0].only, photos[1].cells[1].files), (1, 0), "two paths, one file");
        assert!(m.rows(b"Phot", &[], |_, _, _| true).is_empty(), "prefix stops at '/'");
        // b.jpg, half/top.pdf (its other copy is corrupt), bad.pdf (corrupt), new.bin (unhashed).
        assert_eq!(m.totals(), Totals { files: 5, below: 4, once: 3, corrupt: 1 });
        assert_eq!(m.vols.iter().map(|v| v.files).collect::<Vec<_>>(), [5, 3, 2], "every catalogued file counts here");
    }

    #[test]
    fn wiping_and_filters_recount() {
        let m = map("");
        let r = m.rows(b"Photos", &[1], |_, _, _| true);
        assert_eq!((r[0].copies, r[0].below), (2, 0));
        assert_eq!((r[1].copies, r[1].places, r[1].below), (0, 0, 1), "b.jpg would be lost");
        assert_eq!(m.rows(b"Photos", &[1, 2], |_, _, _| true)[0].copies, 1);
        assert_eq!(names(&m.rows(b"Photos", &[], |_, _, below| below)), ["2023"]);
    }

    #[test]
    fn partitions_of_one_disk_are_one_copy() {
        let mut m = map("");
        m.vols[1].device = m.vols[0].device; // Backup is now a partition of Archive's disk
        let r = m.rows(b"Photos", &[3], |_, _, _| true);
        assert_eq!((r[0].copies, r[0].below), (1, 1));
        assert_eq!((r[0].cells[0].only, r[0].cells[1].only), (0, 0), "on both volumes, so not only on either");
    }

    #[test]
    fn policy_applies_per_file() {
        assert_eq!(map("[[rule]]\nglob = \"**\"\ncopies = 0").totals().below, 0);
        let m = map("[[rule]]\nglob = \"2020/**\"\ncopies = 3\nlocations = 3");
        assert_eq!(m.rows(b"Photos", &[], |_, _, _| true)[0].below, 1, "strictest rule over all its paths");
    }
}
