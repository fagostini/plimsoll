//! Offline queries: everything here reads the ledger only, never the volumes.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;

pub fn human(bytes: u64) -> String {
    let mut v = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if v < 1024.0 {
            return format!("{v:.1} {unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1} TiB")
}

/// "1500", "500K", "1.5M", "2G" (binary units) → bytes.
pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let mult: u64 = match unit.to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => bail!("bad size \"{s}\"; use e.g. 500K, 1M, 2G"),
    };
    let n: f64 = num.trim().parse().map_err(|_| anyhow::anyhow!("bad size \"{s}\""))?;
    anyhow::ensure!(n >= 0.0, "size can't be negative");
    Ok((n * mult as f64) as u64)
}

/// "90s", "30m", "2h", "1h30m" → duration.
pub fn parse_duration(s: &str) -> Result<std::time::Duration> {
    let mut total = 0u64;
    let mut num = String::new();
    for c in s.trim().chars() {
        match c {
            '0'..='9' => num.push(c),
            's' | 'm' | 'h' | 'd' if !num.is_empty() => {
                let mult = match c {
                    's' => 1,
                    'm' => 60,
                    'h' => 3600,
                    _ => 86_400,
                };
                total += num.parse::<u64>()? * mult;
                num.clear();
            }
            _ => bail!("bad duration \"{s}\"; use e.g. 30m, 2h, 1h30m"),
        }
    }
    anyhow::ensure!(num.is_empty() && !s.trim().is_empty(), "bad duration \"{s}\"; use e.g. 30m, 2h, 1h30m");
    Ok(std::time::Duration::from_secs(total))
}

/// 64 hex chars → 32 bytes.
pub fn parse_hex32(s: &str) -> Option<Vec<u8>> {
    parse_hex(s, 32)
}

pub fn parse_hex(s: &str, bytes: usize) -> Option<Vec<u8>> {
    if s.len() != bytes * 2 || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

pub fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A volume named by label (case-insensitive) or UUID (or a unique UUID prefix of 4+ chars).
pub fn resolve_volume(db: &Connection, name: &str) -> Result<Option<(i64, String)>> {
    let mut st = db.prepare(
        "SELECT id, label, uuid FROM volume
         WHERE label = ?1 COLLATE NOCASE OR uuid = ?1 OR (length(?1) >= 4 AND substr(uuid, 1, length(?1)) = ?1)
         ORDER BY (uuid = ?1) DESC, (label = ?1 COLLATE NOCASE) DESC",
    )?;
    let rows: Vec<(i64, String, String)> =
        st.query_map([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    match rows.as_slice() {
        [] => Ok(None),
        [(id, label, _)] => Ok(Some((*id, label.clone()))),
        // An exact UUID always wins over label/prefix matches.
        [(id, label, uuid), ..] if uuid == name => Ok(Some((*id, label.clone()))),
        many => bail!(
            "\"{name}\" matches several volumes; use a UUID:\n{}",
            many.iter().map(|(_, l, u)| format!("  {u}  {l}")).collect::<Vec<_>>().join("\n")
        ),
    }
}

/// `Label`, `Label:/dir`, or `uuid:dir`. Labels and stacked-fs UUIDs may contain ':',
/// so try the longest left side first (a short one could be a mere UUID prefix).
pub fn resolve_location(db: &Connection, spec: &str) -> Result<(i64, String, Vec<u8>)> {
    let splits = spec.rmatch_indices(':').map(|(i, _)| (&spec[..i], &spec[i + 1..]));
    for (vol, path) in std::iter::once((spec, "")).chain(splits) {
        if let Some((id, label)) = resolve_volume(db, vol)? {
            let path = path.trim_matches('/').as_bytes().to_vec();
            return Ok((id, label, path));
        }
    }
    bail!("no volume called \"{spec}\" (see `plimsoll volumes`)")
}

pub fn volumes(db: &Connection, w: &mut dyn Write) -> Result<()> {
    let rows = volume_rows(db)?;
    let head = ["LABEL", "FS", "FILES", "SIZE", "LAST SCAN", "LOCATION", "UUID", "DEVICE"].map(String::from);
    table(w, std::iter::once(&head).chain(rows.iter().map(|r| &r.1)), &[2, 3])
}

/// (volume id, [label, fs, files, size, last scan, location, uuid, device], path to rescan).
pub fn volume_rows(db: &Connection) -> Result<Vec<(i64, [String; 8], String)>> {
    let mut st = db.prepare(&format!(
        "SELECT v.label, v.fstype, d.serial, v.uuid, coalesce(d.location, '-'),
           (SELECT count(*) FROM file f WHERE f.volume_id = v.id AND f.state != 'gone'),
           (SELECT coalesce(sum(size), 0) FROM file f WHERE f.volume_id = v.id AND f.state != 'gone'),
           (SELECT datetime(max(finished), 'unixepoch', 'localtime') FROM scan s WHERE s.volume_id = v.id)
           , v.id, {},
           (SELECT finished IS NULL FROM scan s WHERE s.volume_id = v.id ORDER BY s.id DESC LIMIT 1)
         FROM volume v JOIN device d ON d.id = v.device_id ORDER BY d.serial, v.label",
        crate::store::RESCAN_ROOT
    ))?;
    let rows = st.query_map([], |r| {
        Ok((r.get(8)?, [
            r.get::<_, String>(0)?,
            r.get(1)?,
            r.get::<_, i64>(5)?.to_string(),
            human(r.get::<_, i64>(6)? as u64),
            // Newest scan stopped or still running: say so up front (the column is narrow in the GUI).
            match (r.get::<_, Option<String>>(7)?, r.get::<_, Option<bool>>(10)? == Some(true)) {
                (None, false) => "never".into(),
                (None, true) => "incomplete".into(),
                (Some(t), false) => t,
                (Some(t), true) => format!("incomplete; last full {t}"),
            },
            r.get(4)?,
            r.get(3)?,
            r.get(2)?,
        ], r.get(9)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Print aligned columns; `right` lists right-aligned column indexes.
pub fn table<'a, const N: usize>(
    w: &mut dyn Write,
    rows: impl Iterator<Item = &'a [String; N]> + Clone,
    right: &[usize],
) -> Result<()> {
    let mut width = [0; N];
    for r in rows.clone() {
        for (i, c) in r.iter().enumerate() {
            width[i] = width[i].max(c.chars().count());
        }
    }
    for r in rows {
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| if right.contains(&i) { format!("{c:>0$}", width[i]) } else { format!("{c:<0$}", width[i]) })
            .collect();
        writeln!(w, "{}", cells.join("  ").trim_end())?;
    }
    Ok(())
}

/// Glob on the file name, or on the whole path if the pattern contains '/'.
pub fn find(db: &Connection, pattern: &str, volume: Option<i64>, w: &mut dyn Write) -> Result<u64> {
    let rows = find_rows(db, pattern, volume, usize::MAX, |_, _| Ok(Some(())))?;
    for (f, ()) in &rows {
        writeln!(w, "{}  {}  {}", f.loc, human(f.size), f.mtime)?;
    }
    Ok(rows.len() as u64)
}

pub struct Found {
    /// VOLUME:/path
    pub loc: String,
    pub size: u64,
    pub mtime: String,
}

/// Up to `limit` matches, each with what `judge(path, hash)` made of it; None leaves the file out.
pub fn find_rows<T>(
    db: &Connection,
    pattern: &str,
    volume: Option<i64>,
    limit: usize,
    judge: impl Fn(&[u8], Option<&[u8]>) -> Result<Option<T>>,
) -> Result<Vec<(Found, T)>> {
    let on_path = pattern.contains('/');
    let glob = globset::GlobBuilder::new(pattern.trim_start_matches('/'))
        .case_insensitive(true)
        .literal_separator(on_path)
        .build()?
        .compile_matcher();
    // ponytail: full table scan, ~1 s per few million rows; add an FTS5 trigram index if that hurts
    let mut st = db.prepare(
        "SELECT v.label, f.path, f.size, datetime(f.mtime_ns / 1000000000, 'unixepoch', 'localtime'), f.hash
         FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE f.state != 'gone' AND (?1 IS NULL OR f.volume_id = ?1)
         ORDER BY v.label, f.path",
    )?;
    let mut rows = st.query(params![volume])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        if out.len() >= limit {
            break;
        }
        let path = lossy(&r.get::<_, Vec<u8>>(1)?);
        let subject = if on_path { path.as_str() } else { path.rsplit('/').next().unwrap_or(&path) };
        if glob.is_match(subject) && let Some(t) = judge(r.get_ref(1)?.as_blob()?, r.get_ref(4)?.as_blob_or_null()?)? {
            let label: String = r.get(0)?;
            out.push((Found { loc: format!("{label}:/{path}"), size: r.get::<_, i64>(2)? as u64, mtime: r.get(3)? }, t));
        }
    }
    Ok(out)
}

pub fn ls(db: &Connection, vol: i64, dir: &[u8], w: &mut dyn Write) -> Result<()> {
    // The file itself?
    let file: Option<(i64, String)> = db
        .query_row(
            "SELECT size, datetime(mtime_ns / 1000000000, 'unixepoch', 'localtime') FROM file
             WHERE volume_id = ?1 AND path = ?2 AND state != 'gone'",
            params![vol, dir],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((size, mtime)) = file {
        writeln!(w, "{}  {}  {mtime}", lossy(dir.rsplit(|&c| c == b'/').next().unwrap_or(dir)), human(size as u64))?;
        return Ok(());
    }

    let rows: Vec<[String; 6]> = ls_rows(db, vol, dir, |_, _, _| Some(false))?
        .into_iter()
        .map(|e| {
            let (name, files) = match e.files {
                Some(n) => (format!("{}/", lossy(&e.name)), format!("{n} {}", if n == 1 { "file" } else { "files" })),
                None => (lossy(&e.name), String::new()),
            };
            [name, human(e.size), files, e.copies.to_string(), e.places.to_string(), e.mtime]
        })
        .collect();
    table(w, rows.iter(), &[1, 3, 4])
}

/// A child of a catalogued directory.
pub struct Entry {
    pub name: Vec<u8>,
    pub size: u64,
    /// How many files a folder holds; None for a file.
    pub files: Option<u64>,
    /// Of a folder: the fewest among its files.
    pub copies: u32,
    pub places: u32,
    /// Files `judge` marked.
    pub marked: u64,
    pub mtime: String,
}

/// (copies, places) of a content hash, counted like `at-risk` does.
pub fn counts(db: &Connection, hash: &[u8]) -> Result<(u32, u32)> {
    Ok(db
        .prepare_cached(
            "SELECT count(DISTINCT v.device_id), count(DISTINCT nullif(d.location, ''))
             FROM file f JOIN volume v ON v.id = f.volume_id JOIN device d ON d.id = v.device_id
             WHERE f.hash = ?1 AND f.state = 'ok'",
        )?
        .query_row([hash], |r| {
            let (c, l): (u32, u32) = (r.get(0)?, r.get(1)?);
            Ok((c, if c == 0 { 0 } else { l.max(1) }))
        })?)
}

/// `tally` of the volumes holding each content, for content on more than one.
fn on_several_volumes(db: &Connection, tally: impl Fn(&[i64]) -> (u32, u32)) -> Result<HashMap<Vec<u8>, (u32, u32)>> {
    let mut st = db.prepare("SELECT hash, volume_id FROM file INDEXED BY file_hash WHERE state = 'ok' AND hash IS NOT NULL ORDER BY hash")?;
    let mut rows = st.query([])?;
    let mut out = HashMap::new();
    let (mut hash, mut vols) = (Vec::new(), Vec::<i64>::new());
    loop {
        let row = rows.next()?;
        let next = row.map(|r| Ok::<_, rusqlite::Error>((r.get_ref(0)?.as_blob()?, r.get(1)?))).transpose()?;
        if next.is_none_or(|(h, _)| h != hash) {
            if vols.len() > 1 {
                out.insert(hash.clone(), tally(&vols));
            }
            vols.clear();
        }
        let Some((h, v)) = next else { return Ok(out) };
        if h != hash {
            hash.clear();
            hash.extend_from_slice(h);
        }
        if !vols.contains(&v) {
            vols.push(v);
        }
    }
}

/// Children of a catalogued directory, folders first. Copies and places count like `at-risk`
/// does (distinct disks; unhashed = 1). `judge(path, copies, places)` marks a file (Some(true))
/// or leaves it out (None); a folder is listed if any file inside it is kept, and counts only those.
pub fn ls_rows(db: &Connection, vol: i64, dir: &[u8], judge: impl Fn(&[u8], u32, u32) -> Option<bool>) -> Result<Vec<Entry>> {
    list(db, vol, dir, judge, 50_000)
}

fn list(
    db: &Connection,
    vol: i64,
    dir: &[u8],
    judge: impl Fn(&[u8], u32, u32) -> Option<bool>,
    max_lookups: usize,
) -> Result<Vec<Entry>> {
    // Children: a blob range [dir/, dir0) uses the (volume_id, path) index. '0' is '/' + 1.
    let (lo, hi) = if dir.is_empty() {
        (Vec::new(), vec![0xff; 1])
    } else {
        ([dir, b"/"].concat(), [dir, b"0"].concat())
    };
    let disks: HashMap<i64, (i64, String)> = db
        .prepare("SELECT v.id, v.device_id, coalesce(d.location, '') FROM volume v JOIN device d ON d.id = v.device_id")?
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<Result<_, _>>()?;
    let tally = |vols: &[i64]| {
        let held: Vec<_> = vols.iter().filter_map(|v| disks.get(v)).collect();
        let devices: HashSet<i64> = held.iter().map(|d| d.0).collect();
        let places: HashSet<&str> = held.iter().map(|d| d.1.as_str()).filter(|l| !l.is_empty()).collect();
        (devices.len() as u32, if devices.is_empty() { 0 } else { (places.len() as u32).max(1) })
    };
    // One index lookup per file, until there are so many that reading the whole index in order is
    // quicker than jumping around in it.
    let mut on = db.prepare("SELECT volume_id FROM file WHERE hash = ?1 AND state = 'ok'")?;
    let mut lookups = 0;
    let mut known: HashMap<Vec<u8>, (u32, u32)> = HashMap::new(); // content found many times over
    let mut shared: Option<HashMap<Vec<u8>, (u32, u32)>> = None; // all content on several volumes
    let mut count = |hash: &[u8], ok: bool| -> Result<(u32, u32)> {
        // Only a good file is sure to be a copy itself; a corrupt one always needs the lookup.
        if ok && let Some(s) = &shared {
            return Ok(s.get(hash).copied().unwrap_or((1, 1)));
        }
        if let Some(&c) = known.get(hash) {
            return Ok(c);
        }
        let (mut n, mut vols) = (0, Vec::<i64>::new());
        let mut rows = on.query([hash])?;
        while let Some(r) = rows.next()? {
            n += 1;
            let v = r.get(0)?;
            if !vols.contains(&v) {
                vols.push(v);
            }
        }
        let c = tally(&vols);
        if n > 8 {
            known.insert(hash.to_vec(), c);
        }
        lookups += 1;
        if lookups == max_lookups {
            shared = Some(on_several_volumes(db, tally)?);
        }
        Ok(c)
    };
    // The date is only shown for files directly in `dir`, and slow to format for all below it.
    let mut st = db.prepare(
        "SELECT path, size, CASE WHEN instr(substr(path, length(?2) + 1), x'2f') = 0
                                 THEN datetime(mtime_ns / 1000000000, 'unixepoch', 'localtime') END, hash, state = 'ok'
         FROM file WHERE volume_id = ?1 AND path >= ?2 AND path < ?3 AND state != 'gone'",
    )?;
    let mut rows = st.query(params![vol, lo, hi])?;
    let mut dirs: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut files: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    let mut any = false;
    while let Some(r) = rows.next()? {
        any = true;
        let (copies, places) = match r.get_ref(3)?.as_blob_or_null()? {
            Some(h) => count(h, r.get(4)?)?,
            None => (1, 1),
        };
        let path: Vec<u8> = r.get(0)?;
        let Some(marked) = judge(&path, copies, places) else { continue };
        let marked = marked as u64;
        let size = r.get::<_, i64>(1)? as u64;
        let rest = &path[lo.len()..];
        match rest.iter().position(|&c| c == b'/') {
            Some(i) => {
                let name = rest[..i].to_vec();
                let d = dirs.entry(name.clone()).or_insert(Entry { name, size: 0, files: Some(0), copies, places, marked: 0, mtime: String::new() });
                d.files = d.files.map(|n| n + 1);
                d.size += size;
                d.copies = d.copies.min(copies);
                d.places = d.places.min(places);
                d.marked += marked;
            }
            None => {
                files.insert(rest.to_vec(), Entry { name: rest.to_vec(), size, files: None, copies, places, marked, mtime: r.get(2)? });
            }
        }
    }
    if !any {
        bail!("nothing catalogued at that path");
    }
    Ok(dirs.into_values().chain(files.into_values()).collect())
}

fn csv(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// CSV of every catalogued file (gone ones too, with their state).
pub fn export(db: &Connection, volume: Option<i64>, w: &mut dyn Write) -> Result<()> {
    writeln!(w, "volume_uuid,volume_label,path,size,mtime_ns,blake3,state")?;
    let mut st = db.prepare(
        "SELECT v.uuid, v.label, f.path, f.size, f.mtime_ns, lower(hex(f.hash)), f.state
         FROM file f JOIN volume v ON v.id = f.volume_id
         WHERE ?1 IS NULL OR f.volume_id = ?1 ORDER BY v.uuid, f.path",
    )?;
    let mut rows = st.query(params![volume])?;
    while let Some(r) = rows.next()? {
        let f = [
            r.get::<_, String>(0)?,
            r.get(1)?,
            lossy(&r.get::<_, Vec<u8>>(2)?),
            r.get::<_, i64>(3)?.to_string(),
            r.get::<_, i64>(4)?.to_string(),
            r.get(5)?,
            r.get(6)?,
        ];
        writeln!(w, "{}", f.iter().map(|s| csv(s)).collect::<Vec<_>>().join(","))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::store::SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO device(id, serial) VALUES (1, 'disk-a'), (2, 'disk-b');
             INSERT INTO volume(id, uuid, device_id, label, fstype) VALUES
               (1, 'aaaa-1111', 1, 'Archive', 'ext4'), (2, 'bbbb-2222', 2, 'Backup', 'exfat'),
               (3, 'cccc-3333', 2, 'Backup', 'exfat'), (4, 'dddd:x/y', 1, 'enc', 'ecryptfs');
             INSERT INTO scan(id, volume_id, prefix, started, finished) VALUES (1, 1, x'', 0, 0);",
        )
        .unwrap();
        for (path, size, state) in [
            ("Photos/2014/IMG_1.CR2", 100, "ok"),
            ("Photos/2014/img_2.cr2", 200, "ok"),
            ("Photos/2015/IMG_3.CR2", 300, "ok"),
            ("Photos/old.CR2", 5, "gone"),
            ("Docs/a, \"b\".txt", 7, "ok"),
            ("top.txt", 1, "ok"),
        ] {
            db.execute(
                "INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at, state) VALUES (1, ?1, ?2, 0, x'00ff', 1, ?3)",
                params![path.as_bytes(), size, state],
            )
            .unwrap();
        }
        db
    }

    fn out(f: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> String {
        let mut v = Vec::new();
        f(&mut v).unwrap();
        String::from_utf8(v).unwrap()
    }

    #[test]
    fn parses_sizes_and_hashes() {
        assert_eq!(parse_size("1500").unwrap(), 1500);
        assert_eq!(parse_size("500K").unwrap(), 512_000);
        assert_eq!(parse_size("1.5m").unwrap(), 1_572_864);
        assert_eq!(parse_size("2GiB").unwrap(), 2 << 30);
        assert!(parse_size("3X").is_err() && parse_size("-1").is_err() && parse_size("M").is_err());
        assert_eq!(parse_duration("1h30m").unwrap().as_secs(), 5400);
        assert_eq!(parse_duration("45s").unwrap().as_secs(), 45);
        assert!(parse_duration("30").is_err() && parse_duration("").is_err() && parse_duration("2x").is_err());
        assert_eq!(parse_hex32(&"0aFF".repeat(16)).unwrap()[..2], [0x0a, 0xff]);
        assert!(parse_hex32("abc").is_none() && parse_hex32(&"zz".repeat(32)).is_none());
    }

    #[test]
    fn resolves_volumes_and_locations() {
        let db = ledger();
        assert_eq!(resolve_volume(&db, "archive").unwrap().unwrap().0, 1);
        assert_eq!(resolve_volume(&db, "bbbb").unwrap().unwrap().0, 2);
        assert!(resolve_volume(&db, "Backup").is_err(), "two volumes share the label");
        assert!(resolve_volume(&db, "zzz").unwrap().is_none());
        assert_eq!(resolve_location(&db, "Archive:/Photos/2014/").unwrap().2, b"Photos/2014");
        assert_eq!(resolve_location(&db, "Archive").unwrap().2, b"");
        // UUIDs with ':' still work.
        assert_eq!(resolve_location(&db, "dddd:x/y:/Docs").unwrap(), (4, "enc".into(), b"Docs".to_vec()));
    }

    #[test]
    fn find_globs_names_or_paths_case_insensitively() {
        let db = ledger();
        let s = out(|w| find(&db, "img_*.cr2", None, w).map(|_| ()));
        assert_eq!(s.lines().count(), 3, "{s}");
        assert!(!s.contains("old.CR2"), "gone files are hidden");
        assert_eq!(find(&db, "Photos/2014/*", None, &mut Vec::new()).unwrap(), 2);
        assert_eq!(find(&db, "Photos/*", None, &mut Vec::new()).unwrap(), 0, "* doesn't cross '/' in path mode");
        assert_eq!(find(&db, "*.txt", Some(2), &mut Vec::new()).unwrap(), 0);
    }

    #[test]
    fn ls_aggregates_directories() {
        let db = ledger();
        let s = out(|w| ls(&db, 1, b"", w));
        let lines: Vec<&str> = s.lines().collect();
        assert!(lines[0].starts_with("Docs/") && lines[0].contains("1 file ") || lines[0].ends_with("1 file"), "{s}");
        assert!(lines[1].starts_with("Photos/") && lines[1].contains("3 files") && lines[1].contains("600.0 B"), "{s}");
        assert!(lines[2].starts_with("top.txt"));
        // "Photos" must not pick up a sibling like "Photos2"; and a file path lists itself.
        assert_eq!(out(|w| ls(&db, 1, b"Photos/2014", w)).lines().count(), 2);
        assert!(out(|w| ls(&db, 1, b"top.txt", w)).starts_with("top.txt"));
        assert!(ls(&db, 1, b"nope", &mut Vec::new()).is_err());
        // One disk only: every file has 1 copy; a folder survives the filter if any file inside does.
        assert_eq!(ls_rows(&db, 1, b"", |_, c, _| (c == 1).then_some(true)).unwrap().len(), 3);
        assert!(ls_rows(&db, 1, b"", |_, c, _| (c >= 2).then_some(true)).unwrap().is_empty());
        let photos = &ls_rows(&db, 1, b"", |p, _, _| Some(p.ends_with(b"CR2"))).unwrap()[1];
        assert_eq!((photos.copies, photos.files, photos.marked), (1, Some(3), 2), "folder shows fewest copies");
        assert_eq!(counts(&db, &[0, 0xff]).unwrap(), (1, 1));
    }

    #[test]
    fn ls_counts_disks_and_places() {
        let db = ledger();
        db.execute_batch("UPDATE device SET location = 'home' WHERE id = 1; UPDATE device SET location = 'office' WHERE id = 2").unwrap();
        let add = |vol: i64, path: &str, hash: Option<u8>, state: &str| {
            db.execute(
                "INSERT INTO file(volume_id, path, size, mtime_ns, hash, seen_at, state) VALUES (?1, ?2, 1, 0, ?3, 1, ?4)",
                params![vol, path.as_bytes(), hash.map(|h| vec![h; 32]), state],
            )
            .unwrap();
        };
        for (vol, path, hash, state) in [
            (1, "c/disks", Some(1), "ok"),
            (2, "x1", Some(1), "ok"),
            (3, "x1", Some(1), "ok"), // same disk as volume 2
            (1, "c/partitions", Some(2), "ok"),
            (4, "x2", Some(2), "ok"), // same disk as volume 1
            (1, "c/lost-twin", Some(3), "ok"),
            (2, "x3", Some(3), "gone"),
            (1, "c/bad", Some(4), "corrupt"),
            (1, "c/unhashed", None, "ok"),
        ] {
            add(vol, path, hash, state);
        }
        for i in 0..10 {
            add(1, &format!("c/many{i}"), Some(5), "ok");
        }
        add(2, "x5", Some(5), "ok");
        for max_lookups in [usize::MAX, 1] {
            let rows = list(&db, 1, b"c", |_, _, _| Some(false), max_lookups).unwrap();
            let got = |n: &str| rows.iter().find(|e| e.name == n.as_bytes()).map(|e| (e.copies, e.places)).unwrap();
            assert_eq!(got("disks"), (2, 2));
            assert_eq!(got("partitions"), (1, 1));
            assert_eq!(got("lost-twin"), (1, 1));
            assert_eq!(got("bad"), (0, 0));
            assert_eq!(got("unhashed"), (1, 1));
            assert!((0..10).all(|i| got(&format!("many{i}")) == (2, 2)));
            assert!(rows.iter().all(|e| !e.mtime.is_empty()));
        }
    }

    #[test]
    fn export_quotes_csv() {
        let db = ledger();
        let s = out(|w| export(&db, None, w));
        assert_eq!(s.lines().count(), 7);
        assert!(s.contains("aaaa-1111,Archive,\"Docs/a, \"\"b\"\".txt\",7,0,00ff,ok"), "{s}");
        assert!(s.contains("Photos/old.CR2,5,0,00ff,gone"));
    }
}
