mod query;
mod scan;
mod store;
mod volume;

use anyhow::{Context, Result};
use query::human;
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
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Catalog a mounted volume, or a directory on it. Safe to interrupt and rerun.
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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(store::default_path);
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
        Cmd::Export { volume } => {
            let db = ledger()?;
            let v = vol_id(&db, volume)?;
            query::export(&db, v, &mut out)?;
        }
        Cmd::Scan { path, label, excludes, jobs } => {
            let explicit = label.is_some();
            let vol = volume::identify(&path, label)?;
            let mut db = store::open(&db_path)?;
            let vol_id = store::upsert_volume(&db, &vol, explicit)?;
            // Parallel reads on an HDD thrash the head; one reader is faster.
            let jobs = jobs.unwrap_or_else(|| {
                if vol.rotational { 1 } else { std::thread::available_parallelism().map_or(4, |n| n.get()) }
            });
            eprintln!(
                "scanning {} — volume \"{}\" ({}, {}) on {}",
                vol.scan_root.display(),
                vol.label,
                vol.fstype,
                vol.uuid,
                vol.device_serial
            );
            let st = scan::scan(&mut db, &vol, vol_id, &scan::Options { excludes, jobs }, |s| {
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
    }
    Ok(())
}
