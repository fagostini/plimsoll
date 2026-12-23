//! Tags stored by content hash: a tag follows a file to every copy, and survives
//! rescans, renames and `forget`, so a tagged file whose last copy vanished still shows up.

use crate::query::{human, lossy, table};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::io::Write;

/// A content hash and where it was seen (VOLUME:/path).
pub type Tagged = (Vec<u8>, String);

/// (hash, VOLUME:/path) of the file at `path`, or of every file under it ("" = whole volume),
/// plus how many files there are not hashed yet (cloud-only, or scan interrupted).
pub fn hashes_at(db: &Connection, vol: i64, path: &[u8]) -> Result<(Vec<Tagged>, u64)> {
    // Same blob range as `ls_rows`: [path/, path0), '0' being '/' + 1; everything for the root.
    let (lo, hi) = if path.is_empty() { (Vec::new(), vec![0xff]) } else { ([path, b"/"].concat(), [path, b"0"].concat()) };
    let mut st = db.prepare(
        "SELECT f.hash, v.label, f.path FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE f.volume_id = ?1 AND f.state != 'gone' AND (f.path = ?2 OR (f.path >= ?3 AND f.path < ?4))",
    )?;
    let all: Vec<(Option<Vec<u8>>, String)> = st
        .query_map(params![vol, path, lo, hi], |r| {
            Ok((r.get(0)?, format!("{}:/{}", r.get::<_, String>(1)?, lossy(&r.get::<_, Vec<u8>>(2)?))))
        })?
        .collect::<Result<_, _>>()?;
    if all.is_empty() {
        bail!("nothing catalogued at that path");
    }
    let unhashed = all.iter().filter(|h| h.0.is_none()).count() as u64;
    Ok((all.into_iter().filter_map(|(h, seen)| Some((h?, seen))).collect(), unhashed))
}

/// Add (or remove) tag `name` on these (hash, where seen); returns how many changed.
pub fn set(db: &mut Connection, name: &str, hashes: &[Tagged], add: bool) -> Result<usize> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "tag name can't be empty");
    let sql = if add {
        "INSERT OR IGNORE INTO tag(name, hash, seen) VALUES (?1, ?2, ?3)"
    } else {
        "DELETE FROM tag WHERE name = ?1 AND hash = ?2"
    };
    let tx = db.transaction()?;
    let mut n = 0;
    {
        let mut st = tx.prepare(sql)?;
        for (h, seen) in hashes {
            n += if add { st.execute(params![name, h, seen])? } else { st.execute(params![name, h])? };
        }
    }
    tx.commit()?;
    Ok(n)
}

/// Every tag: files (distinct contents), size, and how many have no copy left.
pub fn list(db: &Connection, w: &mut dyn Write) -> Result<()> {
    let mut st = db.prepare(
        "SELECT name, count(*),
           sum(coalesce((SELECT size FROM file f WHERE f.hash = t.hash LIMIT 1), 0)),
           sum(NOT EXISTS (SELECT 1 FROM file f WHERE f.hash = t.hash AND f.state != 'gone'))
         FROM tag t GROUP BY name ORDER BY name",
    )?;
    let rows: Vec<[String; 4]> = st
        .query_map([], |r| {
            let lost: i64 = r.get(3)?;
            Ok([
                r.get(0)?,
                r.get::<_, i64>(1)?.to_string(),
                human(r.get::<_, i64>(2)? as u64),
                if lost > 0 { lost.to_string() } else { String::new() },
            ])
        })?
        .collect::<Result<_, _>>()?;
    let head = ["TAG", "FILES", "SIZE", "NO COPY LEFT"].map(String::from);
    table(w, std::iter::once(&head).chain(&rows), &[1, 2, 3])
}

/// One copy of a tagged file, or (`size` None) a tagged file with no copy left.
pub struct Item {
    /// VOLUME:/path, or where it was tagged if no copy is left.
    pub loc: String,
    pub size: Option<u64>,
    pub corrupt: bool,
    pub hash: Vec<u8>,
}

/// Every copy of every file tagged `name`; files with no copy left come last.
pub fn items(db: &Connection, name: &str) -> Result<Vec<Item>> {
    let mut st = db.prepare(
        "SELECT v.label, f.path, f.size, f.state, t.seen, t.hash
         FROM tag t LEFT JOIN file f ON f.hash = t.hash AND f.state != 'gone'
           LEFT JOIN volume v ON v.id = f.volume_id
         WHERE t.name = ?1 ORDER BY v.label IS NULL, v.label, f.path, t.hash",
    )?;
    let mut rows = st.query([name.trim()])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let hash = r.get(5)?;
        out.push(match r.get::<_, Option<String>>(0)? {
            Some(label) => Item {
                loc: format!("{label}:/{}", lossy(&r.get::<_, Vec<u8>>(1)?)),
                size: Some(r.get::<_, i64>(2)? as u64),
                corrupt: r.get::<_, String>(3)? == "corrupt",
                hash,
            },
            None => Item { loc: r.get(4)?, size: None, corrupt: false, hash },
        });
    }
    Ok(out)
}

/// Prints `items`. Returns false if no file has that tag.
pub fn show(db: &Connection, name: &str, w: &mut dyn Write) -> Result<bool> {
    let items = items(db, name)?;
    for i in &items {
        match i.size {
            Some(s) => writeln!(w, "{}  {}{}", i.loc, human(s), if i.corrupt { "  CORRUPT" } else { "" })?,
            None => writeln!(w, "NO COPY LEFT  was {}", i.loc)?,
        }
    }
    Ok(!items.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_follow_content_across_volumes_and_forgets() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::store::SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO device(id, serial) VALUES (1, 'a'), (2, 'b');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES (1, 'u1', 1, 'Laptop', 'ext4'), (2, 'u2', 2, 'Backup', 'ext4');
             INSERT INTO scan(id, volume_id, prefix, started) VALUES (1, 1, x'', 0);
             INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at) VALUES
               (1, 'Taxes/2024.pdf', 10, 0, x'01', 1), (1, 'Taxes/2025.pdf', 20, 0, x'02', 1),
               (1, 'Taxes/cloud.pdf', 5, 0, NULL, 1), (1, 'Taxes2/x.pdf', 1, 0, x'03', 1),
               (2, 'old/2024 copy.pdf', 10, 0, x'01', 1);
             UPDATE file SET path = CAST(path AS BLOB); -- the ledger stores raw bytes",
        )
        .unwrap();

        let (hashes, unhashed) = hashes_at(&db, 1, b"Taxes").unwrap();
        assert_eq!((hashes.len(), unhashed), (2, 1), "folder, not its 'Taxes2' sibling");
        assert_eq!(hashes_at(&db, 1, b"").unwrap().0.len(), 3, "whole volume");
        assert!(hashes_at(&db, 1, b"nope").is_err());

        assert_eq!(set(&mut db, "taxes", &hashes, true).unwrap(), 2);
        assert_eq!(set(&mut db, "TAXES", &hashes, true).unwrap(), 0, "names ignore case");

        let out = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut v = Vec::new();
            f(&mut v);
            String::from_utf8(v).unwrap()
        };
        let s = out(&|w| assert!(show(&db, "Taxes", w).unwrap()));
        assert!(s.contains("Backup:/old/2024 copy.pdf"), "the tag reaches the copy on another drive:\n{s}");
        assert_eq!(s.lines().count(), 3);

        // Laptop forgotten: the 2024 return lives on in Backup, the 2025 one is gone everywhere.
        db.execute("DELETE FROM file WHERE volume_id = 1", []).unwrap();
        let s = out(&|w| assert!(show(&db, "taxes", w).unwrap()));
        assert!(s.contains("Backup:/old/2024 copy.pdf") && s.contains("NO COPY LEFT  was Laptop:/Taxes/2025.pdf"), "{s}");
        let s = out(&|w| list(&db, w).unwrap());
        assert!(s.lines().nth(1).unwrap().split_whitespace().collect::<Vec<_>>() == ["taxes", "2", "10.0", "B", "1"], "{s}");

        assert_eq!(set(&mut db, "taxes", &[(vec![1], String::new())], false).unwrap(), 1);
        assert!(!show(&db, "nothing", &mut Vec::new()).unwrap());
    }
}
