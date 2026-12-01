//! Make another copy: copy files below policy from a plugged-in drive to another one.
//! Each file is hashed as it is read and must match the ledger; it is written under a
//! temporary name, synced, then renamed. Nothing is ever overwritten. The caller then
//! scans the destination, which re-reads every copy and records it.

use crate::accounting::{Policy, below_policy};
use crate::query::lossy;
use crate::volume::{self, Volume};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub struct Item {
    pub hash: Vec<u8>,
    pub size: u64,
    pub src: PathBuf,
    /// Where it goes, relative to the destination folder: LABEL/path.
    pub rel: PathBuf,
}

#[derive(Default)]
pub struct Skipped {
    /// No drive holding a copy is plugged in.
    pub unplugged: u64,
    /// Not hashed (cloud-only, scan unfinished) or corrupt with no good copy: nothing to check a copy against.
    pub unchecked: u64,
}

/// Files below policy that the destination disk doesn't already hold, each with a plugged-in source.
pub fn plan(db: &Connection, policy: &Policy, dest: &Volume, min_size: u64) -> Result<(Vec<Item>, Skipped)> {
    let dest_dev: Option<i64> =
        db.query_row("SELECT id FROM device WHERE serial = ?1", [&dest.device_serial], |r| r.get(0)).optional()?;
    // Every copy of each piece of content, in hash order: (hash, size, [(volume id, label, path)]).
    type Copies = Vec<(i64, String, Vec<u8>)>;
    let mut by_hash: Vec<(Vec<u8>, u64, Copies)> = Vec::new();
    let mut skipped = Skipped::default();
    below_policy(db, policy, |r, _| match r.hash {
        _ if r.size < min_size => {}
        Some(h) if !r.corrupt => match by_hash.last_mut() {
            Some(last) if last.0 == h => last.2.push((r.volume_id, r.label, r.path)),
            _ => by_hash.push((h, r.size, vec![(r.volume_id, r.label, r.path)])),
        },
        _ => skipped.unchecked += 1,
    })?;

    let mut on_dest = db.prepare(
        "SELECT EXISTS (SELECT 1 FROM file f JOIN volume v ON v.id = f.volume_id
                        WHERE f.hash = ?1 AND f.state = 'ok' AND v.device_id = ?2)",
    )?;
    let mut mounted: HashMap<i64, Option<Volume>> = HashMap::new();
    let mut items = Vec::new();
    for (hash, size, copies) in by_hash {
        if dest_dev.is_some() && on_dest.query_row(params![hash, dest_dev], |r| r.get::<_, bool>(0))? {
            continue; // a copy there wouldn't add a disk
        }
        let mut src = None;
        for (vol_id, label, path) in &copies {
            let vol = match mounted.get(vol_id) {
                Some(v) => v,
                None => mounted.entry(*vol_id).or_insert(plugged_in(db, *vol_id)?),
            };
            if let Some(abs) = vol.as_ref().and_then(|v| on_disk(v, path)).filter(|p| p.is_file()) {
                src = Some((abs, label, path));
                break;
            }
        }
        match src {
            Some((src, label, path)) => {
                items.push(Item { hash, size, src, rel: Path::new(label).join(OsStr::from_bytes(path)) })
            }
            None => skipped.unplugged += 1,
        }
    }
    Ok((items, skipped))
}

/// The volume, if it is mounted where it was last seen.
fn plugged_in(db: &Connection, vol_id: i64) -> Result<Option<Volume>> {
    let (uuid, mount): (String, Option<String>) =
        db.query_row("SELECT uuid, last_mount FROM volume WHERE id = ?1", [vol_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(mount.and_then(|m| volume::identify(Path::new(&m), None).ok()).filter(|v| v.uuid == uuid))
}

/// A catalogued path (relative to the filesystem root) on disk, if it lies under what `vol` covers.
fn on_disk(vol: &Volume, rel: &[u8]) -> Option<PathBuf> {
    let tail = if vol.prefix.is_empty() {
        rel
    } else {
        rel.strip_prefix(&vol.prefix[..])?.strip_prefix(b"/")?
    };
    Some(vol.scan_root.join(OsStr::from_bytes(tail)))
}

pub enum Outcome {
    Copied,
    /// Something already has that name at the destination; left alone.
    Exists,
    Failed(String),
}

/// Copy one file to `dst`, checking its content against `hash` on the way.
pub fn copy_one(src: &Path, dst: &Path, hash: &[u8]) -> Outcome {
    if dst.symlink_metadata().is_ok() {
        return Outcome::Exists;
    }
    let part = dst.with_file_name(format!("{}.plimsoll-part", dst.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned())));
    let run = || -> Result<Outcome> {
        fs::create_dir_all(dst.parent().expect("dst has a parent"))?;
        let mut from = File::open(src)?;
        let mtime = from.metadata()?.modified()?;
        let mut to = File::options().write(true).create_new(true).open(&part)?;
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0; 1 << 20];
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            to.write_all(&buf[..n])?;
        }
        if h.finalize().as_bytes() != hash {
            return Ok(Outcome::Failed("source differs from the ledger (edited or corrupt); rescan or verify it".into()));
        }
        to.set_modified(mtime)?;
        to.sync_all()?;
        if dst.symlink_metadata().is_ok() {
            return Ok(Outcome::Exists); // appeared meanwhile; rename would replace it
        }
        fs::rename(&part, dst)?;
        Ok(Outcome::Copied)
    };
    let out = run().unwrap_or_else(|e| Outcome::Failed(e.to_string()));
    if !matches!(out, Outcome::Copied) {
        let _ = fs::remove_file(&part);
    }
    out
}

/// Ledger path (relative to the destination filesystem root) of `rel` copied into `dest`.
pub fn ledger_path(dest: &Volume, rel: &Path) -> Vec<u8> {
    let rel = rel.as_os_str().as_bytes();
    if dest.prefix.is_empty() { rel.to_vec() } else { [&dest.prefix[..], b"/", rel].concat() }
}

/// Did the destination scan record `path` with this content?
pub fn recorded(db: &Connection, vol_id: i64, path: &[u8], hash: &[u8]) -> Result<bool> {
    let h: Option<Option<Vec<u8>>> = db
        .query_row("SELECT hash FROM file WHERE volume_id = ?1 AND path = ?2 AND state = 'ok'", params![vol_id, path], |r| r.get(0))
        .optional()?;
    Ok(h.flatten().as_deref() == Some(hash))
}

pub fn describe(item: &Item) -> String {
    lossy(item.rel.as_os_str().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_checked_content_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("plimsoll-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.txt");
        fs::write(&src, b"hello").unwrap();
        let good = blake3::hash(b"hello").as_bytes().to_vec();

        let dst = dir.join("out/Disk/a.txt");
        assert!(matches!(copy_one(&src, &dst, &good), Outcome::Copied));
        assert_eq!(fs::read(&dst).unwrap(), b"hello");
        assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), fs::metadata(&src).unwrap().modified().unwrap());

        fs::write(&src, b"changed").unwrap();
        assert!(matches!(copy_one(&src, &dst, &good), Outcome::Exists));
        assert_eq!(fs::read(&dst).unwrap(), b"hello", "existing file untouched");

        let other = dir.join("out/Disk/b.txt");
        assert!(matches!(copy_one(&src, &other, &good), Outcome::Failed(_)), "content no longer matches the ledger");
        assert!(!other.exists() && !dir.join("out/Disk/b.txt.plimsoll-part").exists(), "no leftovers");
        fs::remove_dir_all(&dir).unwrap();
    }
}
