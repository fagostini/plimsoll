//! `plimsoll watch`: when a drive or phone appears, ask in a desktop notification
//! before touching it. Known drives: rescan + verify budget, then say what changed.
//! Unknown drives: offer to catalog them. No answer, no scan.

use crate::accounting::{self, Filter, Policy};
use crate::volume::{self, Volume};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

pub struct Opts {
    pub budget: String,
    pub once: bool,
}

/// Removable media and phones: what udisks/gvfs mount for a desktop user.
fn candidates() -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    let uid = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(0);
    let user = std::env::var("USER").unwrap_or_default();
    for root in [format!("/run/media/{user}"), format!("/media/{user}")] {
        out.extend(subdirs(Path::new(&root)));
    }
    for share in subdirs(Path::new(&format!("/run/user/{uid}/gvfs"))) {
        let name = share.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name.starts_with("mtp:") {
            out.extend(subdirs(&share)); // one volume per storage
        } else if name.starts_with("afc:") {
            out.insert(share);
        }
    }
    out
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

fn notify(summary: &str, body: &str) {
    eprintln!("{summary}: {body}");
    let _ = Command::new("notify-send").args(["--app-name=Plimsoll", "--icon=drive-harddisk", summary, body]).status();
}

/// Notification with one button; true only if the user clicked it.
/// notify-send without `--action` support (libnotify < 0.7.10) fails, which counts as "no".
fn ask(summary: &str, body: &str, button: &str) -> bool {
    eprintln!("{summary}: {body}");
    Command::new("notify-send")
        .args(["--app-name=Plimsoll", "--icon=drive-harddisk", &format!("--action=go={button}"), summary, body])
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii() == b"go")
}

/// One scan/verify at a time; prompts wait in parallel so an ignored one doesn't block the next drive.
static BUSY: Mutex<()> = Mutex::new(());

fn below_policy(db: &Connection, policy: &Policy, vol_id: i64) -> Result<u64> {
    accounting::at_risk(db, policy, &Filter { volume: Some(vol_id), min_size: 1, list_files: true }, &mut std::io::sink())
}

pub fn watch(db_path: &Path, policy_path: &Path, o: &Opts) -> Result<()> {
    let exe = std::env::current_exe()?;
    // Drives already plugged in when the watcher starts count as new: that's the boot/login case.
    let mut seen = HashSet::new();
    loop {
        let now = candidates();
        let mut jobs = Vec::new();
        for path in now.difference(&seen) {
            let (exe, db_path, policy_path, path, budget) =
                (exe.clone(), db_path.to_path_buf(), policy_path.to_path_buf(), path.clone(), o.budget.clone());
            jobs.push(std::thread::spawn(move || {
                if let Err(e) = handle(&exe, &db_path, &policy_path, &path, &budget) {
                    notify("Plimsoll", &format!("{}: {e:#}", path.display()));
                }
            }));
        }
        seen = now;
        if o.once {
            jobs.into_iter().for_each(|j| _ = j.join());
            return Ok(());
        }
        // ponytail: 2 s poll of a few dirs; udisks2 signals if this ever shows up in powertop
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn handle(exe: &Path, db_path: &Path, policy_path: &Path, path: &Path, budget: &str) -> Result<()> {
    volume::NO_WRITE.store(true, std::sync::atomic::Ordering::Relaxed);
    let vol: Volume = volume::identify(path, None)?;
    let db = crate::store::open(db_path)?;
    // The folder last scanned, relative to the volume root: the absolute path changes when a
    // drive mounts somewhere new (two drives with one label get `Label1`).
    let known: Option<(i64, String, Vec<u8>)> = db
        .query_row(
            "SELECT v.id, v.label, coalesce((SELECT prefix FROM scan s WHERE s.volume_id = v.id
                                             ORDER BY length(s.prefix) = 0 DESC, s.id DESC LIMIT 1), x'')
             FROM volume v WHERE v.uuid = ?1",
            [&vol.uuid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    drop(db);
    // A volume catalogued as a folder (e.g. Archive/Photos) is rescanned as that folder, not the whole drive.
    let target = known
        .as_ref()
        .map(|k| vol.mount_point.join(std::ffi::OsStr::from_bytes(&k.2)))
        .filter(|r| r.starts_with(path) && r.is_dir());
    let path = target.as_deref().unwrap_or(path);
    // Child processes: same code path as the CLI, and a crash there can't kill the watcher.
    let run = |args: &[&str]| -> Result<i32> {
        let st = Command::new(exe).arg("--db").arg(db_path).arg("--policy").arg(policy_path).args(args).arg(path).status()?;
        Ok(st.code().unwrap_or(-1))
    };

    let Some((vol_id, label, _)) = known else {
        let title = format!("New drive: {}", vol.label);
        if !ask(&title, &format!("Not in the ledger: {}", path.display()), "Catalog") || !path.exists() {
            return Ok(());
        }
        let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        let msg = match run(&["scan"])? {
            0 => "catalogued",
            2 => "catalogued, with read errors; check the drive",
            _ => "scan failed; run `plimsoll scan` on it to see why",
        };
        notify(&vol.label, msg);
        return Ok(());
    };
    if !ask(&label, &format!("Plugged in: {}", path.display()), "Rescan and verify") || !path.exists() {
        return Ok(());
    }
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let db = crate::store::open(db_path)?;
    let policy = Policy::load(policy_path)?;
    let before = below_policy(&db, &policy, vol_id)?;
    drop(db);

    let scan = run(&["scan"])?;
    let verify = if vol.is_phone() { 0 } else { run(&["verify", "--budget", budget])? };

    let db = crate::store::open(db_path)?;
    let after = below_policy(&db, &policy, vol_id)?;
    let mut msg = Vec::new();
    // 0 ok, 1 corrupt (verify), 2 read errors; anything else: the command itself failed.
    if ![0, 2].contains(&scan) {
        msg.push(format!("scan failed; run: plimsoll scan {}", path.display()));
    }
    if ![0, 1, 2].contains(&verify) {
        msg.push(format!("verify failed; run: plimsoll verify {}", path.display()));
    }
    if verify == 1 {
        msg.push(format!("CORRUPT files found; run: plimsoll verify {}", path.display()));
    }
    if scan == 2 || verify == 2 {
        msg.push("read errors; check the drive".to_string());
    }
    match after.cmp(&before) {
        std::cmp::Ordering::Greater => msg.push(format!("{} files now below copy policy ({after} in total)", after - before)),
        std::cmp::Ordering::Less => msg.push(format!("{} fewer files below copy policy ({after} left)", before - after)),
        std::cmp::Ordering::Equal if after > 0 => msg.push(format!("{after} files below copy policy")),
        _ => {}
    }
    if msg.is_empty() {
        msg.push("scanned; every file meets the copy policy".into());
    }
    notify(&label, &msg.join("\n"));
    Ok(())
}
