//! Work out which volume (filesystem) and physical device a path lives on.
//!
//! Linux only: reads /proc/self/mountinfo and the udev database directly,
//! so no D-Bus and no root are needed.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

pub const MARKER: &str = ".plimsoll-volume";

#[derive(Debug, Clone)]
pub struct Volume {
    pub uuid: String,
    /// Physical failure domain: disk serial, or a stand-in when unknown.
    pub device_serial: String,
    pub label: String,
    pub fstype: String,
    pub mount_point: PathBuf,
    /// Canonical on-disk path being scanned.
    pub scan_root: PathBuf,
    /// Scanned directory, relative to the filesystem root (empty = whole volume).
    pub prefix: Vec<u8>,
    pub rotational: bool,
}

impl Volume {
    /// Inode numbers survive remounts only on native Unix filesystems;
    /// exFAT/FAT/SMB/FUSE synthesise them, so they can't be part of the change key.
    pub fn stable_inodes(&self) -> bool {
        matches!(self.fstype.as_str(), "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "zfs" | "f2fs")
    }

    /// FAT stores mtime with 2 s precision and SMB/FUSE may round it.
    pub fn is_phone(&self) -> bool {
        matches!(self.fstype.as_str(), "mtp" | "afc")
    }

    pub fn is_cloud(&self) -> bool {
        self.fstype.starts_with("rclone:")
    }

    pub fn coarse_mtime(&self) -> bool {
        matches!(self.fstype.as_str(), "vfat" | "msdos" | "cifs" | "smb3" | "mtp" | "afc") || self.fstype.starts_with("fuse") || self.fstype.starts_with("gvfs:")
    }
}

#[derive(Debug)]
struct Mount {
    majmin: String,
    root: PathBuf,
    mount_point: PathBuf,
    fstype: String,
    source: String,
}

/// mountinfo escapes space, tab, newline and backslash as \ooo octal.
fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() &&b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            let sep = f.iter().position(|x| *x == "-")?;
            Some(Mount {
                majmin: f.get(2)?.to_string(),
                root: unescape(f.get(3)?),
                mount_point: unescape(f.get(4)?),
                fstype: f.get(sep + 1)?.to_string(),
                source: f.get(sep + 2)?.to_string(),
            })
        })
        .collect()
}

/// Longest mount point containing `path`; on ties the later (over-)mount wins.
fn find_mount<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
        .and_then(|best| mounts.iter().rev().find(|m| m.mount_point == best.mount_point))
}

/// glibc dev_t encoding.
fn majmin(dev: u64) -> String {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    format!("{major}:{minor}")
}

fn udev_props(majmin: &str) -> HashMap<String, String> {
    fs::read_to_string(format!("/run/udev/data/b{majmin}"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("E:")?.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn rotational(majmin: &str) -> bool {
    // A partition's queue/ lives on its parent disk.
    ["queue/rotational", "../queue/rotational"]
        .iter()
        .find_map(|p| fs::read_to_string(format!("/sys/dev/block/{majmin}/{p}")).ok())
        .is_some_and(|s| s.trim() == "1")
}

/// Set by the watcher: identify without writing a marker (it asks before touching a drive).
pub static NO_WRITE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// UUID from the marker file at the volume root, creating it if possible.
/// Read-only shares fall back to a key derived from the mount source.
fn marker_uuid(mount: &Mount) -> Result<(String, bool)> {
    let path = mount.mount_point.join(MARKER);
    if let Ok(s) = fs::read_to_string(&path) {
        if let Some(id) = s.lines().next().filter(|l| !l.trim().is_empty()) {
            return Ok((id.trim().to_string(), false));
        }
    }
    if NO_WRITE.load(std::sync::atomic::Ordering::Relaxed) {
        // No marker yet → not catalogued (unless it was a read-only share, keyed like this).
        return Ok((format!("src:{}", mount.source), false));
    }
    let id = fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().to_string();
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut f) => {
            use std::io::Write;
            writeln!(f, "{id}")?;
            Ok((id, true))
        }
        Err(_) => Ok((format!("src:{}", mount.source), false)),
    }
}

/// Make `dir` the root of a volume of its own (for NAS shares): the agent on the NAS
/// and a network mount on the desktop then agree on its identity and paths.
pub fn make_root(dir: &Path) -> Result<()> {
    let marker = dir.join(MARKER);
    if !marker.exists() {
        let id = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        fs::write(&marker, id).with_context(|| format!("cannot write {}", marker.display()))?;
        eprintln!("note: wrote {}", marker.display());
    }
    Ok(())
}

pub fn identify(path: &Path, label: Option<String>) -> Result<Volume> {
    let path = fs::canonicalize(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mounts = parse_mountinfo(&fs::read_to_string("/proc/self/mountinfo")?);
    let m = find_mount(&mounts, &path).context("path is not on any mounted filesystem")?;
    // A marker below the mount point (a NAS share made with --volume-root) is a volume of its own.
    let root = path.ancestors().take_while(|a| *a != m.mount_point).find(|a| a.join(MARKER).is_file()).map(Path::to_path_buf);
    let mut v = identify_mount(m, &path, label.clone())?;
    if let Some(root) = root {
        let id = fs::read_to_string(root.join(MARKER))?;
        v.uuid = id.lines().next().map(str::trim).filter(|s| !s.is_empty()).context("empty volume marker")?.to_string();
        v.prefix = path.strip_prefix(&root)?.as_os_str().as_bytes().to_vec();
        v.label = label.or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or(v.label);
        v.mount_point = root;
    }
    Ok(v)
}

fn identify_mount(m: &Mount, path: &Path, label: Option<String>) -> Result<Volume> {
    let path = path.to_path_buf();
    match m.fstype.as_str() {
        "fuse.gvfsd-fuse" => return gvfs(m, &path, label),
        "fuse.ifuse" => anyhow::bail!("ifuse mounts carry no device id; open the iPhone in the file manager instead (gvfs, afc://)"),
        _ => {}
    }

    // Bind mounts expose a subdirectory (`root`) of the filesystem.
    let rel = m.root.join(path.strip_prefix(&m.mount_point)?);
    let rel = rel.as_os_str().as_bytes();
    let start = rel.iter().position(|&c| c != b'/').unwrap_or(rel.len());
    let end = rel.iter().rposition(|&c| c != b'/').map_or(start, |i| i + 1);
    let prefix = rel[start..end.max(start)].to_vec();

    // Btrfs reports an anonymous 0:N in mountinfo; the source device is the real one.
    let mm = fs::metadata(&m.source)
        .ok()
        .filter(|md| m.source.starts_with("/dev/") && md.file_type().is_block_device())
        .map(|md| majmin(md.rdev()))
        .unwrap_or_else(|| m.majmin.clone());
    let props = udev_props(&mm);

    // Stacked filesystems (ecryptfs, gocryptfs, mergerfs…) name a directory as
    // their source. Identify that directory instead of writing a marker into it:
    // same disk, and a stable key from the lower volume + path.
    let lower = Path::new(&m.source);
    if !props.contains_key("ID_FS_UUID") && lower.is_absolute() && !m.source.starts_with("/dev/") && lower.is_dir() {
        let l = identify(lower, None)?;
        return Ok(Volume {
            uuid: format!("{}:{}", l.uuid, String::from_utf8_lossy(&l.prefix)),
            device_serial: l.device_serial,
            label: label
                .or_else(|| m.mount_point.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "/".into()),
            fstype: m.fstype.clone(),
            mount_point: m.mount_point.clone(),
            scan_root: path.clone(),
            prefix,
            rotational: l.rotational,
        });
    }

    let (uuid, from_marker) = match props.get("ID_FS_UUID") {
        Some(u) => (u.clone(), false),
        None => {
            let (u, created) = marker_uuid(m)?;
            if created {
                eprintln!("note: no filesystem UUID; wrote {}", m.mount_point.join(MARKER).display());
            }
            (u, true)
        }
    };
    let device_serial = match (props.get("ID_SERIAL"), props.get("ID_PART_TABLE_UUID")) {
        (Some(s), _) => s.clone(),
        // No serial (some USB enclosures, loop images): partitions of one disk
        // share their partition table's UUID, so they still count as one device.
        (None, Some(pt)) => format!("pt:{pt}"),
        // ponytail: an unpartitioned loop image counts as its own device; should be the backing file's disk
        (None, None) if from_marker && !m.source.starts_with("/dev/") => format!("net:{}", m.source),
        (None, None) => format!("fs:{uuid}"),
    };
    let label = label
        .or_else(|| props.get("ID_FS_LABEL").cloned())
        .or_else(|| m.mount_point.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "/".into());

    Ok(Volume {
        uuid,
        device_serial,
        label,
        fstype: props.get("ID_FS_TYPE").cloned().unwrap_or_else(|| m.fstype.clone()),
        mount_point: m.mount_point.clone(),
        scan_root: path.clone(),
        prefix,
        rotational: rotational(&mm),
    })
}

/// gvfs puts every backend under one FUSE mount: <gvfs>/mtp:host=<ID_SERIAL>/<storage>/…
/// or <gvfs>/afc:host=<UDID>/… (iPhone camera roll). No fs UUID, and we never write to a phone,
/// so the volume is keyed by device id + storage name.
fn gvfs(m: &Mount, path: &Path, label: Option<String>) -> Result<Volume> {
    let mut parts = path.strip_prefix(&m.mount_point)?.components();
    let name = |c: Option<std::path::Component>| c.map(|c| c.as_os_str().to_string_lossy().into_owned());
    let share = name(parts.next()).context("scan a phone's folder, not the gvfs root")?;
    let (scheme, params) = share.split_once(':').with_context(|| format!("unexpected gvfs mount: {share}"))?;
    let host = params.strip_prefix("host=").unwrap_or(params);
    let (storage, model) = match scheme {
        "mtp" => {
            let st = name(parts.next()).context("pick a storage on the phone, e.g. \"Internal shared storage\"")?;
            (Some(st), host.rsplit_once('_').map_or(host, |(m, _)| m).replace('_', " "))
        }
        "afc" => (None, "iPhone".to_string()),
        // SMB/SFTP/NFS shares opened in the file manager: keyed by share, one device per share
        // (unless the share carries a marker from the NAS agent, see identify()).
        _ => {
            let rest = parts.as_path().as_os_str().as_bytes().to_vec();
            return Ok(Volume {
                uuid: format!("gvfs:{share}"),
                device_serial: format!("net:{share}"),
                label: label.unwrap_or_else(|| share.clone()),
                fstype: format!("gvfs:{scheme}"),
                prefix: rest,
                mount_point: m.mount_point.join(&share),
                scan_root: path.to_path_buf(),
                rotational: true,
            });
        }
    };
    let root = m.mount_point.join(&share).join(storage.as_deref().unwrap_or(""));
    Ok(Volume {
        uuid: format!("{scheme}:{host}/{}", storage.as_deref().unwrap_or("")),
        device_serial: host.to_string(),
        label: label.unwrap_or_else(|| format!("{model} {}", storage.as_deref().unwrap_or("")).trim().to_string()),
        fstype: scheme.to_string(),
        prefix: parts.as_path().as_os_str().as_bytes().to_vec(),
        mount_point: root,
        scan_root: path.to_path_buf(),
        // ponytail: MTP/AFC serve one request at a time; "rotational" just means one reader
        rotational: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
40 22 8:17 / /run/media/me/My\\040Drive rw,nosuid - exfat /dev/sdb1 rw
41 22 8:17 /photos /srv/photos rw - exfat /dev/sdb1 rw
42 40 0:55 / /run/media/me/My\\040Drive rw - tmpfs tmpfs rw
";

    #[test]
    fn parses_escapes_bind_roots_and_overmounts() {
        let ms = parse_mountinfo(INFO);
        assert_eq!(ms.len(), 4);
        assert_eq!(ms[1].mount_point, PathBuf::from("/run/media/me/My Drive"));
        assert_eq!(ms[1].fstype, "exfat");
        assert_eq!(ms[1].source, "/dev/sdb1");

        let m = find_mount(&ms, Path::new("/srv/photos/2014")).unwrap();
        assert_eq!(m.root, PathBuf::from("/photos"));
        // Prefix match is per component: /srv/photosX is on /.
        assert_eq!(find_mount(&ms, Path::new("/srv/photosX")).unwrap().mount_point, PathBuf::from("/"));
        // Over-mount at the same point: the later one wins.
        assert_eq!(find_mount(&ms, Path::new("/run/media/me/My Drive/a")).unwrap().fstype, "tmpfs");
    }

    #[test]
    fn decodes_dev_t() {
        assert_eq!(majmin(0x10301), "259:1"); // NVMe: major 259 needs 12 bits
        assert_eq!(majmin((8 << 8) | 17), "8:17");
    }

    #[test]
    fn phones_over_gvfs() {
        let ms = parse_mountinfo("31 1 0:74 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw\n");
        let p = Path::new("/run/user/1000/gvfs/mtp:host=Fairphone_FP3_0123456789AB/Internal shared storage/DCIM/Camera");
        let v = gvfs(&ms[0], p, None).unwrap();
        assert_eq!(v.uuid, "mtp:Fairphone_FP3_0123456789AB/Internal shared storage");
        assert_eq!(v.device_serial, "Fairphone_FP3_0123456789AB");
        assert_eq!(v.label, "Fairphone FP3 Internal shared storage");
        assert_eq!(v.prefix, b"DCIM/Camera");
        assert!(v.is_phone() && v.coarse_mtime() && !v.stable_inodes());
        let v = gvfs(&ms[0], Path::new("/run/user/1000/gvfs/afc:host=00008030-ABC/DCIM"), None).unwrap();
        assert_eq!((v.uuid.as_str(), v.label.as_str(), v.prefix.as_slice()), ("afc:00008030-ABC/", "iPhone", &b"DCIM"[..]));
        assert!(gvfs(&ms[0], Path::new("/run/user/1000/gvfs/mtp:host=X"), None).is_err());
        let v = gvfs(&ms[0], Path::new("/run/user/1000/gvfs/smb-share:server=nas,share=photos/2024"), None).unwrap();
        assert_eq!((v.uuid.as_str(), v.device_serial.as_str(), v.prefix.as_slice()), ("gvfs:smb-share:server=nas,share=photos", "net:smb-share:server=nas,share=photos", &b"2024"[..]));
    }
}
