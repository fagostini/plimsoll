//! Cloud remotes through rclone: list with the provider's SHA-1, never download.

use crate::store::now;
use crate::volume::Volume;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use std::path::PathBuf;
use std::process::Command;

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    path: String,
    size: i64,
    mod_time: String,
    #[serde(default)]
    hashes: std::collections::HashMap<String, String>,
}

/// `remote:path` → Volume, if `remote` is a configured rclone remote.
pub fn remote(arg: &str, label: Option<String>) -> Result<Option<Volume>> {
    let Some((name, path)) = arg.split_once(':') else { return Ok(None) };
    let Ok(out) = Command::new("rclone").args(["listremotes", "--long"]).output() else { return Ok(None) };
    let list = String::from_utf8_lossy(&out.stdout);
    let Some(kind) = list.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':').map(str::trim)) else {
        return Ok(None);
    };
    let prefix = path.trim_matches('/').as_bytes().to_vec();
    Ok(Some(Volume {
        uuid: format!("rclone:{name}"),
        // ponytail: one remote = one failure domain; two remotes on one account count twice
        device_serial: format!("rclone:{name}"),
        label: label.unwrap_or_else(|| name.to_string()),
        fstype: format!("rclone:{kind}"),
        mount_point: PathBuf::from(format!("{name}:")),
        scan_root: PathBuf::from(arg),
        prefix,
        rotational: false,
    }))
}

/// "2025-09-17T16:26:50.123Z" / "…+02:00" → Unix ns.
fn parse_time(s: &str) -> Option<i64> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, sec) = (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?, n(17, 19)?);
    let rest = s.get(19..)?;
    let tz_at = rest.find(['Z', '+', '-']).unwrap_or(rest.len());
    let frac = rest[..tz_at].strip_prefix('.').unwrap_or("");
    let ns = format!("{:0<9}", &frac[..frac.len().min(9)]).parse::<i64>().unwrap_or(0);
    let off = match rest.get(tz_at..tz_at + 1) {
        Some(sign @ ("+" | "-")) => {
            let m = rest.get(tz_at + 1..tz_at + 3)?.parse::<i64>().ok()? * 60 + rest.get(tz_at + 4..tz_at + 6)?.parse::<i64>().ok()?;
            if sign == "+" { m * 60 } else { -m * 60 }
        }
        _ => 0,
    };
    // Days from civil (Howard Hinnant).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    Some((days * 86400 + h * 3600 + mi * 60 + sec - off) * 1_000_000_000 + ns)
}

/// Returns (files, gone, not matched to any local file).
pub fn scan(db: &mut Connection, vol: &Volume, vol_id: i64) -> Result<(u64, u64, u64)> {
    let out = Command::new("rclone")
        .args(["lsjson", "-R", "--files-only", "--hash", "--hash-type", "sha1"])
        .arg(&vol.scan_root)
        .output()
        .context("cannot run rclone")?;
    if !out.status.success() {
        bail!("rclone failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let items: Vec<Item> = serde_json::from_slice(&out.stdout).context("unexpected rclone output")?;

    let tx = db.transaction()?;
    tx.execute(
        "INSERT INTO scan(volume_id, prefix, started, root) VALUES (?1, ?2, ?3, ?4)",
        params![vol_id, vol.prefix, now(), vol.scan_root.to_string_lossy()],
    )?;
    let scan_id = tx.last_insert_rowid();
    let t = now();
    {
        // A changed provider hash means new content: drop the matched BLAKE3 so it re-matches.
        let mut up = tx.prepare(
            "INSERT INTO file(volume_id, path, size, mtime_ns, sha1, verified_at, seen_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'ok')
             ON CONFLICT(volume_id, path) DO UPDATE SET
               hash = CASE WHEN sha1 IS excluded.sha1 AND size = excluded.size THEN hash END,
               hashed_at = CASE WHEN sha1 IS excluded.sha1 AND size = excluded.size THEN hashed_at END,
               size = excluded.size, mtime_ns = excluded.mtime_ns, sha1 = excluded.sha1,
               verified_at = excluded.verified_at, seen_at = excluded.seen_at, state = 'ok'",
        )?;
        for it in &items {
            let rel = if vol.prefix.is_empty() { it.path.clone().into_bytes() } else { [&vol.prefix[..], b"/", it.path.as_bytes()].concat() };
            // Providers without SHA-1 (S3 multipart, Dropbox, OneDrive Business) leave it NULL: unmatched.
            // ponytail: sha1 only; md5/quickxor/dropbox hashes when someone has those remotes
            let sha1 = it.hashes.get("sha1").and_then(|h| crate::query::parse_hex(h, 20));
            // Trusting the provider's hash is the only "verify" possible without downloading.
            up.execute(params![vol_id, rel, it.size, parse_time(&it.mod_time).unwrap_or(0), sha1, t, scan_id])?;
        }
    }
    let slash = [&vol.prefix[..], b"/"].concat();
    let gone = tx.execute(
        "UPDATE file SET state='gone' WHERE volume_id=?1 AND seen_at<?2 AND state!='gone'
         AND (length(?3)=0 OR path=?3 OR substr(path, 1, length(?4))=?4)",
        params![vol_id, scan_id, vol.prefix, slash],
    )? as u64;
    crate::store::match_cloud(&tx)?;
    let unmatched: i64 = tx.query_row(
        "SELECT count(*) FROM file WHERE volume_id=?1 AND seen_at=?2 AND hash IS NULL AND size > 0",
        params![vol_id, scan_id],
        |r| r.get(0),
    )?;
    tx.execute("UPDATE scan SET finished=?2, files=?3 WHERE id=?1", params![scan_id, now(), items.len() as i64])?;
    tx.commit()?;
    Ok((items.len() as u64, gone, unmatched as u64))
}

#[cfg(test)]
mod tests {
    #[test]
    fn rfc3339() {
        assert_eq!(super::parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(super::parse_time("2025-09-17T16:26:50Z"), Some(1_758_126_410_000_000_000));
        assert_eq!(super::parse_time("2025-09-17T18:26:50.5+02:00"), Some(1_758_126_410_500_000_000));
        assert_eq!(super::parse_time("2000-03-01T00:00:00.000000000Z"), Some(951_868_800_000_000_000));
    }
}
