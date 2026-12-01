use plimsoll::{accounting, cloud, copy, query, retire, scan, store, tags, verify, volume, watch};

use anyhow::{Context, Result};
use query::human;
use rusqlite::OptionalExtension;
use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::PathBuf;

/// Offline ledger of every file on every drive you own, keyed by content.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Ledger database [default: $XDG_DATA_HOME/plimsoll/ledger.db]
    #[arg(long, global = true, env = "PLIMSOLL_DB")]
    db: Option<PathBuf>,
    /// Copy rules [default: $XDG_CONFIG_HOME/plimsoll/policy.toml; 2 copies if missing]
    #[arg(long, global = true, env = "PLIMSOLL_POLICY")]
    policy: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Catalog a mounted volume or a directory on it, or an rclone remote (REMOTE:path; lists only, never downloads).
    /// Safe to interrupt and rerun.
    Scan {
        path: PathBuf,
        /// Name for this volume (kept across rescans)
        #[arg(long)]
        label: Option<String>,
        /// Extra glob to skip (repeatable)
        #[arg(long = "exclude", short = 'x')]
        excludes: Vec<String>,
        /// Hashing threads [default: 1 on spinning disks, else CPU count]
        #[arg(long, short = 'j')]
        jobs: Option<usize>,
        /// Catalog hidden (dot) files and folders too. Remembered for this volume
        #[arg(long, overrides_with = "no_hidden")]
        hidden: bool,
        /// Skip hidden files again (the default); ones already catalogued are marked gone
        #[arg(long, overrides_with = "hidden")]
        no_hidden: bool,
        /// Make PATH a volume of its own (writes .plimsoll-volume there). For NAS shares:
        /// the NAS agent and the desktop's network mount then see the same volume
        #[arg(long)]
        volume_root: bool,
    },
    /// Merge another ledger, e.g. the NAS agent's (SHARE/.plimsoll-ledger.db over the network mount).
    /// Per volume, the newer scan wins
    Import { ledger: PathBuf },
    /// Re-read files on a mounted volume to catch silent corruption (oldest-verified first).
    /// Exit 1 if anything is corrupt.
    Verify {
        path: PathBuf,
        /// Stop after this long, e.g. 30m, 2h; the rest waits for the next run
        #[arg(long)]
        budget: Option<String>,
        /// Hashing threads [default: 1 on spinning disks, else CPU count]
        #[arg(long, short = 'j')]
        jobs: Option<usize>,
    },
    /// Stay running: when a drive or phone is plugged in, ask (desktop notification) before
    /// scanning it; catalogued drives are rescanned and verified for --budget. Run as a systemd user service (contrib/plimsoll.service)
    Watch {
        /// Verify time per drive, per plug-in
        #[arg(long, default_value = "10m")]
        budget: String,
        /// Handle what is plugged in now, then exit
        #[arg(long)]
        once: bool,
    },
    /// List catalogued volumes
    Volumes,
    /// Find files by name glob (or path glob if it contains '/'); works with drives unplugged
    Find {
        pattern: String,
        /// Only this volume (label or UUID)
        #[arg(long, short)]
        volume: Option<String>,
    },
    /// List a catalogued directory: VOLUME or VOLUME:/path
    Ls { location: String },
    /// Write every catalogued file as CSV to stdout
    Export {
        /// Only this volume (label or UUID)
        volume: Option<String>,
    },
    /// Show every copy of a file: a local path (hashed now), VOLUME:/path, or a BLAKE3 hex hash. Exit 1 if below policy
    Copies { file: String },
    /// List files below the copy policy, largest folders first. Exit 1 if any.
    AtRisk {
        /// Only files on this volume
        #[arg(long, short)]
        volume: Option<String>,
        /// Ignore files smaller than this (e.g. 500K, 1M, 2G)
        #[arg(long, default_value = "1")]
        min_size: String,
        /// One line per file instead of per folder
        #[arg(long)]
        files: bool,
    },
    /// Make another copy: copy files below policy from plugged-in drives into DEST/LABEL/path,
    /// checking each against the ledger, then scan DEST so the copies count. Never overwrites.
    /// Asks first. Exit 2 if some files couldn't be copied
    CopyAtRisk {
        /// Folder on another disk (created if missing)
        dest: PathBuf,
        /// Ignore files smaller than this (e.g. 500K, 1M, 2G)
        #[arg(long, default_value = "1")]
        min_size: String,
        /// Only list what would be copied
        #[arg(long)]
        dry_run: bool,
        /// Don't ask for confirmation
        #[arg(long, short)]
        yes: bool,
    },
    /// Tag files by content: VOLUME:/path to a file or folder (repeatable). The tag follows every
    /// copy, on any drive, and outlives them all
    Tag {
        name: String,
        #[arg(required = true)]
        locations: Vec<String>,
    },
    /// Remove a tag from files (VOLUME:/path to a file or folder, repeatable), on every copy
    Untag {
        name: String,
        #[arg(required = true)]
        locations: Vec<String>,
    },
    /// List tags, or every copy of the files with one tag. Exit 1 if that tag has no files
    Tags { name: Option<String> },
    /// Show or set where a volume's disk is kept (e.g. home, offsite); "" clears it
    Location { volume: String, name: Option<String> },
    /// Remove a volume and its catalogued files from the ledger (scanned by mistake, or wiped).
    /// Files on the drive are not touched; scan it again to bring it back
    Forget { volume: String },
    /// Can this volume be wiped? Exit 0 only if every file keeps its required copies elsewhere
    Retire {
        volume: String,
        /// Also retire the other partitions on the same disk
        #[arg(long)]
        whole_disk: bool,
        /// Only trust copies read back (hashed or verified) within this many days
        #[arg(long, default_value_t = 180)]
        max_age: u32,
        /// Require a complete scan of the retired volume within this many days
        #[arg(long, default_value_t = 7)]
        scan_age: u32,
        /// List every problem file, not just the first 20 per section
        #[arg(long)]
        all: bool,
    },
}

/// Exit code when a command fails outright. Not 1: that is a negative answer (corrupt files,
/// below policy, not safe to wipe, nothing found), and the watcher and GUI must tell them apart.
const FAILED: i32 = 3;

fn main() {
    match run() {
        Ok(()) => {}
        // `plimsoll find … | head` closing the pipe early is not an error.
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe) => {}
        Err(e) => {
            eprintln!("Error: {e:?}");
            std::process::exit(FAILED);
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(store::default_path);
    let policy_path = cli.policy.unwrap_or_else(accounting::default_policy_path);
    // Queries must not create an empty ledger as a side effect.
    let ledger = || -> Result<rusqlite::Connection> {
        anyhow::ensure!(db_path.exists(), "no ledger at {} yet; run `plimsoll scan PATH` first", db_path.display());
        store::open(&db_path)
    };
    let vol_id = |db: &rusqlite::Connection, name: Option<String>| -> Result<Option<i64>> {
        name.map(|n| {
            query::resolve_volume(db, &n)?
                .map(|(id, _)| id)
                .with_context(|| format!("no volume called \"{n}\" (see `plimsoll volumes`)"))
        })
        .transpose()
    };
    let mut out = std::io::stdout().lock();
    match cli.cmd {
        Cmd::Watch { budget, once } => {
            query::parse_duration(&budget)?;
            watch::watch(&db_path, &policy_path, &watch::Opts { budget, once })?
        }
        Cmd::Volumes => query::volumes(&ledger()?, &mut out)?,
        Cmd::Find { pattern, volume } => {
            let db = ledger()?;
            let v = vol_id(&db, volume)?;
            if query::find(&db, &pattern, v, &mut out)? == 0 {
                std::process::exit(1);
            }
        }
        Cmd::Ls { location } => {
            let db = ledger()?;
            let (id, _, dir) = query::resolve_location(&db, &location)?;
            query::ls(&db, id, &dir, &mut out)?;
        }
        Cmd::CopyAtRisk { dest, min_size, dry_run, yes } => {
            let mut db = ledger()?;
            let policy = accounting::Policy::load(&policy_path)?;
            if !dry_run {
                std::fs::create_dir_all(&dest).with_context(|| format!("cannot create {}", dest.display()))?;
            }
            // A dry run creates nothing: look at the nearest folder that exists.
            let dvol = volume::identify(dest.ancestors().find(|p| p.exists()).unwrap_or(&dest), None)?;
            anyhow::ensure!(!dvol.is_phone() && !dvol.is_cloud(), "copying to a phone or cloud remote is not supported");
            let (items, skipped) = copy::plan(&db, &policy, &dvol, query::parse_size(&min_size)?)?;
            let bytes: u64 = items.iter().map(|i| i.size).sum();
            if skipped.unplugged > 0 {
                writeln!(out, "{} file(s) below policy skipped: no drive holding them is plugged in", skipped.unplugged)?;
            }
            if skipped.unchecked > 0 {
                writeln!(out, "{} file(s) skipped: not hashed yet, or corrupt with no good copy (see `plimsoll at-risk`)", skipped.unchecked)?;
            }
            if items.is_empty() {
                writeln!(out, "Nothing to copy to {}.", dvol.label)?;
                return Ok(());
            }
            if dry_run {
                for i in &items {
                    writeln!(out, "{}  {}", copy::describe(i), human(i.size))?;
                }
            }
            writeln!(out, "{} file(s), {}, to copy into {}", items.len(), human(bytes), dest.display())?;
            if dry_run {
                return Ok(());
            }
            if !yes {
                use std::io::IsTerminal;
                anyhow::ensure!(std::io::stdin().is_terminal(), "not a terminal; add --yes to copy without asking");
                write!(out, "Copy them? [y/N] ")?;
                out.flush()?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !answer.trim().eq_ignore_ascii_case("y") {
                    return Ok(());
                }
            }
            // ponytail: no free-space check up front; a full disk fails each file cleanly (part file removed)
            let (mut done, mut failed, mut exists) = (Vec::new(), 0u64, 0u64);
            let mut labels = std::collections::BTreeSet::new();
            for (n, i) in items.iter().enumerate() {
                eprint!("\r\x1b[K{}/{} {}", n + 1, items.len(), copy::describe(i));
                let _ = std::io::stderr().flush();
                match copy::copy_one(&i.src, &dest.join(&i.rel), &i.hash) {
                    copy::Outcome::Copied => {
                        labels.insert(i.rel.iter().next().expect("LABEL/path").to_owned());
                        done.push(i);
                    }
                    copy::Outcome::Exists => exists += 1,
                    copy::Outcome::Failed(why) => {
                        eprintln!("\r\x1b[K{}: {why}", i.src.display());
                        failed += 1;
                    }
                }
            }
            eprint!("\r\x1b[K");
            // Scan what was written: re-reads every copy, and the ledger then counts it.
            let vol_id = store::upsert_volume(&db, &dvol, false)?;
            let hidden: bool = db.query_row("SELECT hidden FROM volume WHERE id=?1", [vol_id], |r| r.get(0))?;
            for label in &labels {
                let sub = volume::identify(&dest.join(label), None)?;
                eprintln!("scanning {}", sub.scan_root.display());
                let o = scan::Options { excludes: Vec::new(), hidden, jobs: default_jobs(None, &sub) };
                scan::scan(&mut db, &sub, vol_id, &o, |_| {})?;
            }
            let mut unconfirmed = 0u64;
            for i in &done {
                if !copy::recorded(&db, vol_id, &copy::ledger_path(&dvol, &i.rel), &i.hash)? {
                    eprintln!("not confirmed by the scan (hidden or excluded name, or bad copy): {}", dest.join(&i.rel).display());
                    unconfirmed += 1;
                }
            }
            let bytes: u64 = done.iter().map(|i| i.size).sum();
            writeln!(out, "copied {} file(s) ({}), {} confirmed by re-reading", done.len(), human(bytes), done.len() as u64 - unconfirmed)?;
            if exists > 0 {
                writeln!(out, "{exists} skipped: a file with that name already exists at the destination")?;
            }
            if failed + unconfirmed > 0 {
                writeln!(out, "{} failed (see above)", failed + unconfirmed)?;
                std::process::exit(2);
            }
        }
        Cmd::Tag { ref name, ref locations } | Cmd::Untag { ref name, ref locations } => {
            let add = matches!(cli.cmd, Cmd::Tag { .. });
            let mut db = ledger()?;
            let (mut hashes, mut unhashed) = (Vec::new(), 0);
            for loc in locations {
                let (id, _, path) = query::resolve_location(&db, loc)?;
                let (h, u) = tags::hashes_at(&db, id, &path).with_context(|| loc.clone())?;
                hashes.extend(h);
                unhashed += u;
            }
            let n = tags::set(&mut db, name, &hashes, add)?;
            writeln!(out, "{} {n} file(s)", if add { "tagged" } else { "untagged" })?;
            if unhashed > 0 {
                eprintln!("note: {unhashed} file(s) not hashed yet (cloud-only or scan unfinished) were skipped");
            }
        }
        Cmd::Tags { name: None } => tags::list(&ledger()?, &mut out)?,
        Cmd::Tags { name: Some(name) } => {
            if !tags::show(&ledger()?, &name, &mut out)? {
                std::process::exit(1);
            }
        }
        Cmd::Export { volume } => {
            let db = ledger()?;
            let v = vol_id(&db, volume)?;
            query::export(&db, v, &mut out)?;
        }
        Cmd::Copies { file } => {
            let db = ledger()?;
            let policy = accounting::Policy::load(&policy_path)?;
            let local = std::path::Path::new(&file);
            let hash = if let Some(h) = query::parse_hex32(&file) {
                h
            } else if local.is_file() {
                let mut h = blake3::Hasher::new();
                h.update_reader(std::fs::File::open(local)?)?;
                h.finalize().as_bytes().to_vec()
            } else {
                anyhow::ensure!(!local.is_dir(), "{file} is a directory; try `plimsoll at-risk --volume …`");
                let (id, _, path) = query::resolve_location(&db, &file)?;
                let h: Option<Option<Vec<u8>>> = db
                    .query_row("SELECT hash FROM file WHERE volume_id = ?1 AND path = ?2", rusqlite::params![id, path], |r| {
                        r.get(0)
                    })
                    .optional()?;
                h.with_context(|| format!("{file} is not in the ledger"))?
                    .with_context(|| format!("{file} is not hashed yet; rescan its volume"))?
            };
            if !accounting::copies(&db, &policy, &hash, &mut out)?.1 {
                std::process::exit(1);
            }
        }
        Cmd::AtRisk { volume, min_size, files } => {
            let db = ledger()?;
            let policy = accounting::Policy::load(&policy_path)?;
            let f = accounting::Filter {
                volume: vol_id(&db, volume)?,
                min_size: query::parse_size(&min_size)?,
                list_files: files,
            };
            if accounting::at_risk(&db, &policy, &f, &mut out)? > 0 {
                std::process::exit(1);
            }
        }
        Cmd::Retire { volume, whole_disk, max_age, scan_age, all } => {
            let db = ledger()?;
            let policy = accounting::Policy::load(&policy_path)?;
            let id = vol_id(&db, Some(volume))?.expect("name given");
            let o = retire::Opts { whole_disk, max_age_days: max_age, scan_age_days: scan_age, show_all: all };
            if !retire::retire(&db, &policy, id, &o, &mut out)? {
                std::process::exit(1);
            }
        }
        Cmd::Location { volume, name } => {
            let db = ledger()?;
            let (id, label) = query::resolve_volume(&db, &volume)?
                .with_context(|| format!("no volume called \"{volume}\" (see `plimsoll volumes`)"))?;
            let dev = "(SELECT device_id FROM volume WHERE id = ?1)";
            match name {
                Some(n) => {
                    let n = Some(n.trim()).filter(|s| !s.is_empty());
                    db.execute(&format!("UPDATE device SET location = ?2 WHERE id = {dev}"), rusqlite::params![id, n])?;
                    let others: i64 = db.query_row(
                        &format!("SELECT count(*) - 1 FROM volume WHERE device_id = {dev}"),
                        [id],
                        |r| r.get(0),
                    )?;
                    let also = if others > 0 { format!(" (and {others} other volume(s) on the same disk)") } else { String::new() };
                    writeln!(out, "{label}{also}: location {}", n.unwrap_or("cleared"))?;
                }
                None => {
                    let loc: Option<String> =
                        db.query_row(&format!("SELECT location FROM device WHERE id = {dev}"), [id], |r| r.get(0))?;
                    writeln!(out, "{}", loc.as_deref().unwrap_or("-"))?;
                }
            }
        }
        Cmd::Forget { volume } => {
            let mut db = ledger()?;
            let (id, label) = query::resolve_volume(&db, &volume)?
                .with_context(|| format!("no volume called \"{volume}\" (see `plimsoll volumes`)"))?;
            let files = store::forget(&mut db, id)?;
            writeln!(out, "forgot {label} ({files} files)")?;
        }
        Cmd::Scan { path, label, .. } if !path.exists() && cloud::remote(&path.to_string_lossy(), None)?.is_some() => {
            let explicit = label.is_some();
            let vol = cloud::remote(&path.to_string_lossy(), label)?.expect("checked");
            let mut db = store::open(&db_path)?;
            let vol_id = store::upsert_volume(&db, &vol, explicit)?;
            eprintln!("listing {} — volume \"{}\" ({})", path.display(), vol.label, vol.fstype);
            let (files, gone, unmatched) = cloud::scan(&mut db, &vol, vol_id)?;
            eprintln!("done: {files} files, {gone} gone, {unmatched} not matched to any scanned local file");
        }
        Cmd::Import { ledger: bundle } => {
            let mut db = store::open(&db_path)?;
            for (label, files, done) in store::import(&mut db, &bundle)? {
                let what = if done { "imported" } else { "skipped (this ledger's scan is as new or newer)" };
                writeln!(out, "{label}: {files} files {what}")?;
            }
        }
        Cmd::Scan { path, label, excludes, jobs, hidden, no_hidden, volume_root } => {
            if volume_root {
                volume::make_root(&path)?;
            }
            let explicit = label.is_some();
            let vol = volume::identify(&path, label)?;
            let mut db = store::open(&db_path)?;
            let vol_id = store::upsert_volume(&db, &vol, explicit)?;
            if hidden || no_hidden {
                db.execute("UPDATE volume SET hidden=?2 WHERE id=?1", rusqlite::params![vol_id, hidden])?;
            }
            let hidden: bool = db.query_row("SELECT hidden FROM volume WHERE id=?1", [vol_id], |r| r.get(0))?;
            let jobs = default_jobs(jobs, &vol);
            eprintln!(
                "scanning {} — volume \"{}\" ({}, {}) on {}",
                vol.scan_root.display(),
                vol.label,
                vol.fstype,
                vol.uuid,
                vol.device_serial
            );
            let st = scan::scan(&mut db, &vol, vol_id, &scan::Options { excludes, hidden, jobs }, |s| {
                let rate = s.bytes_hashed as f64 / s.elapsed.as_secs_f64().max(0.001);
                eprint!("\r\x1b[K{} files, {} hashed ({}, {}/s)", s.files, s.hashed, human(s.bytes_hashed), human(rate as u64));
                let _ = std::io::stderr().flush();
            })?;
            eprintln!(
                "\r\x1b[Kdone in {:.1}s: {} files, {} hashed ({}), {} gone, {} errors",
                st.elapsed.as_secs_f64(),
                st.files,
                st.hashed,
                human(st.bytes_hashed),
                st.gone,
                st.errors
            );
            if st.errors > 0 {
                std::process::exit(2);
            }
        }
        Cmd::Verify { path, budget, jobs } => {
            let vol = volume::identify(&path, None)?;
            let db = ledger()?;
            let known: bool =
                db.query_row("SELECT count(*) > 0 FROM volume WHERE uuid = ?1", [&vol.uuid], |r| r.get(0))?;
            anyhow::ensure!(known, "{} is not in the ledger yet; run `plimsoll scan` on it first", vol.label);
            let vol_id = store::upsert_volume(&db, &vol, false)?;
            let o = verify::Opts { budget: budget.as_deref().map(query::parse_duration).transpose()?, jobs: default_jobs(jobs, &vol) };
            eprintln!("verifying {} — volume \"{}\"", vol.scan_root.display(), vol.label);
            // Buffer the report so it isn't interleaved with the progress line.
            let mut report = Vec::new();
            let st = verify::verify(
                &db,
                &vol,
                vol_id,
                &o,
                |s| {
                    let rate = s.bytes as f64 / s.elapsed.as_secs_f64().max(0.001);
                    eprint!("\r\x1b[K{} verified, {} corrupt ({}, {}/s)", s.verified, s.corrupt, human(s.bytes), human(rate as u64));
                    let _ = std::io::stderr().flush();
                },
                &mut report,
            )?;
            eprint!("\r\x1b[K");
            out.write_all(&report)?;
            writeln!(
                out,
                "{}verified {} files ({}) in {:.1}s: {} corrupt, {} edited since last scan (re-hashed), {} recovered",
                if st.corrupt + st.recovered > 0 { "\n" } else { "" },
                st.verified + st.edited,
                human(st.bytes),
                st.elapsed.as_secs_f64(),
                st.corrupt,
                st.edited,
                st.recovered
            )?;
            if st.missing > 0 {
                writeln!(out, "{} files are no longer there; run `plimsoll scan` to update the catalog", st.missing)?;
            }
            if st.left > 0 {
                writeln!(out, "{} files left for next time (budget reached); the oldest-verified go first", st.left)?;
            }
            if st.corrupt > 0 {
                std::process::exit(1);
            }
            if st.errors > 0 {
                std::process::exit(2);
            }
        }
    }
    Ok(())
}

/// Parallel reads on an HDD thrash the head; one reader is faster.
fn default_jobs(jobs: Option<usize>, vol: &volume::Volume) -> usize {
    jobs.unwrap_or_else(|| if vol.rotational { 1 } else { std::thread::available_parallelism().map_or(4, |n| n.get()) })
}
