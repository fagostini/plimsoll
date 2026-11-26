//! `plimsoll watch`: when a known drive or phone appears, rescan it, spend a
//! verify budget on it, and say what changed in a desktop notification.
//! Unknown drives only get a hint; cataloguing is the user's call.

use crate::accounting::{self, Filter, Policy};
use crate::volume::{self, Volume};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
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

fn below_policy(db: &Connection, policy: &Policy, vol_id: i64) -> Result<u64> {
    accounting::at_risk(db, policy, &Filter { volume: Some(vol_id), min_size: 1, list_files: true }, &mut std::io::sink())
}

pub fn watch(db_path: &Path, policy_path: &Path, o: &Opts) -> Result<()> {
    let exe = std::env::current_exe()?;
    // Drives already plugged in when the watcher starts count as new: that's the boot/login case.
    let mut seen = HashSet::new();
    loop {
        let now = candidates();
        for path in now.difference(&seen) {
            if let Err(e) = handle(&exe, db_path, policy_path, path, &o.budget) {
                notify("Plimsoll", &format!("{}: {e:#}", path.display()));
            }
        }
        seen = now;
        if o.once {
            return Ok(());
        }
        // ponytail: 2 s poll of a few dirs; udisks2 signals if this ever shows up in powertop
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn handle(exe: &Path, db_path: &Path, policy_path: &Path, path: &Path, budget: &str) -> Result<()> {
    let vol: Volume = volume::identify(path, None)?;
    let db = crate::store::open(db_path)?;
    let known: Option<(i64, String)> =
        db.query_row("SELECT id, label FROM volume WHERE uuid = ?1", [&vol.uuid], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((vol_id, label)) = known else {
        notify(&format!("New drive: {}", vol.label), &format!("Not in the ledger. To catalog it: plimsoll scan {}", path.display()));
        return Ok(());
    };
    let policy = Policy::load(policy_path)?;
    let before = below_policy(&db, &policy, vol_id)?;
    drop(db);

    // Child processes: same code path as the CLI, and a crash there can't kill the watcher.
    let run = |args: &[&str]| -> Result<i32> {
        let st = Command::new(exe).arg("--db").arg(db_path).arg("--policy").arg(policy_path).args(args).arg(path).status()?;
        Ok(st.code().unwrap_or(-1))
    };
    let scan = run(&["scan"])?;
    let verify = if vol.is_phone() { 0 } else { run(&["verify", "--budget", budget])? };

    let db = crate::store::open(db_path)?;
    let after = below_policy(&db, &policy, vol_id)?;
    let mut msg = Vec::new();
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
