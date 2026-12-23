# 07 — Storage Ledger (**Plimsoll**)

> One offline ledger of every file on every drive, NAS share and backup you own, keyed by content. It tells you how many copies of each file exist, which files exist only once, which copies have silently rotted, and whether a drive is safe to wipe.
> **Language:** Rust

---

## 1. Summary

**Problem.** People who keep data on several external drives and a NAS lose track of what is where. Each question needs a different tool:

| Question | Tool today | What's missing |
|---|---|---|
| "Where is that file? The drive is in a drawer." | Disk catalogs: NeoFinder, DiskCatalogMaker, WinCatalog; on Linux Katalog, VVV, catcli | They take snapshots only and don't know about copies |
| "What's duplicated?" | Duplicate finders: File Hunter, dupeGuru, czkawka | One-off scans, no history |
| "Has anything silently changed?" | Bit-rot checkers: RotByte, RotGuard, Checksoomer | Each keeps its own database, one folder at a time |
| "Can I wipe this old drive?" | Nobody | Users guess, or keep every drive forever |
| "Which files exist only once?" | Nobody (Tusk does this, but Mac-only and per project folder) | — |

All five questions can be answered from **one table: (content hash → list of places it lives)**. No current tool builds that table across all of a person's storage.

**Closest competitors.**
- **Katalog** (Qt, GPL-3, ~170★): offline catalogs with optional SHA-256, duplicates, diffs between catalogs and backup between catalogs. It has no copy counts, no failure domains, no re-verification over time and no "safe to wipe" answer. It is the main threat if it adds these.
- **Tusk** (macOS, paid): verified copies with BLAKE3 and "blocks deletion until copies are verified". It is a backup app organised by project folder, capped at 100k files per project, with no NAS support.

**Target user.** A Linux user with 3–10 external drives, a home NAS and maybe an offsite drive: photographers, homelab owners, data hoarders, families with decades of photos.

**Why Rust.** The work is hashing terabytes and walking millions of files. Every library it needs already exists: `blake3` (SIMD, multithreaded), the `ignore` crate (parallel walk plus gitignore-style excludes), `rusqlite`, `zbus` for udisks2, and `slint` for a cross-platform GUI. A single static binary also runs on a NAS (see M8).

---

## 2. Scope

### MVP (M1–M5)
- **Read-only.** Plimsoll never modifies, moves or deletes user files. The only thing it writes on a volume is one small marker file, and that is optional.
- Scan a mounted path (a local disk, external drive or SMB/NFS mount) into a catalog. Rescans are incremental.
- Browse and search catalogs while drives are unplugged.
- Copy accounting: copies per file, files that exist only once, and copies that share one physical disk or one location.
- **Retire report**: "if I wipe volume X, which files would fall below my copy rule?" Exit code 0 means safe.
- **Verify**: re-hash files to find bit rot, and tell the user where a good copy lives.

### Phase 2 (M6–M10)
- **Phones over USB (M6)**: Android through MTP (gvfs) and iPhone through AFC (gvfs `afc://`, libimobiledevice). Read-only, nothing installed on the phone.
- **Cloud remotes (M7)** through `rclone lsjson --hash`, matched against local files by a second hash (see §4).
- Auto-scan and verify when a drive is plugged in (daemon, M8). Slint desktop app (M9). Agent that runs on the NAS (M10).

### Later
- Android helper app (Flutter, could reuse Hearth's code): faster than MTP, real mtimes, and scanning over Wi-Fi. Only if MTP turns out too slow or flaky.
- A "make another copy" action: copy at-risk files to a chosen volume and verify them. This is the first write feature, behind confirmation.
- Tags stored by hash, so they follow content across drives. Full-text or semantic search over the catalog (gaps #4 and #6 in `00-file-management-gaps.md`).

### Non-goals
- Being a backup or sync tool. Plimsoll *audits* copies; restic, Borg, rsync and Syncthing *make* them.
- Deleting duplicates automatically.
- Photo or media management.

---

## 3. Architecture

```
┌─────────────── plimsoll (one binary) ─────────────────────────────────┐
│                                                                       │
│  CLI (clap) ─┐                          ┌─ Slint app (M9, plimsoll-gui) │
│              ▼                          ▼                             │
│           core library: scan · query · accounting · verify            │
│              │                                                        │
│  Scanner ──► ignore::WalkParallel ──► stat ──► (changed?) blake3      │
│              │                                                        │
│  VolumeId ──► udisks2 (zbus): fs UUID, disk serial, mount point       │
│              └► .plimsoll-volume marker file (fallback, network shares)  │
│              │                                                        │
│  Store ────► SQLite (WAL) ~/.local/share/plimsoll/ledger.db              │
│                                                                       │
│  Daemon (M8) ─► udisks2 InterfacesAdded / mount signals               │
│                 → incremental scan + verify budget → notification     │
│                                                                       │
│  Agent (M10)─► `plimsoll scan --volume-root` on the NAS (static musl)    │
│                → `plimsoll import SHARE/.plimsoll-ledger.db` on desktop  │
└───────────────────────────────────────────────────────────────────────┘
```

One crate with a library and binaries. The Slint app is a second binary built on the same library.

---

## 4. Data model (SQLite)

```sql
CREATE TABLE device (            -- physical failure domain
  id INTEGER PRIMARY KEY,
  serial TEXT UNIQUE,            -- udev ID_SERIAL / NAS host id
  label TEXT,
  location TEXT                  -- user-set: 'home', 'offsite', 'nas'…
);
CREATE TABLE volume (
  id INTEGER PRIMARY KEY,
  uuid TEXT UNIQUE,              -- fs UUID, or marker-file UUID
  device_id INTEGER REFERENCES device,
  label TEXT,
  kind TEXT,                     -- 'working' | 'backup' | 'archive'
  last_mount TEXT,               -- last seen mount path
  last_scan INTEGER, last_verify INTEGER
);
CREATE TABLE file (
  id INTEGER PRIMARY KEY,
  volume_id INTEGER NOT NULL REFERENCES volume,
  path TEXT NOT NULL,            -- relative to volume root
  size INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  inode INTEGER,                 -- hardlinks on one volume ≠ copies
  hash BLOB,                     -- blake3, 32 bytes; NULL = not yet hashed
  hashed_at INTEGER, verified_at INTEGER,
  seen_at INTEGER NOT NULL,      -- last scan that saw it
  state TEXT NOT NULL DEFAULT 'ok', -- 'ok' | 'gone' | 'corrupt'
  UNIQUE (volume_id, path)
);
CREATE INDEX file_hash ON file(hash);
CREATE INDEX file_size ON file(size);

-- v2 (M7): file.sha1 BLOB + index, to match cloud copies by the provider's hash.
-- ponytail: one column, not an alt_hash table; add the table when an md5/quickxor-only remote shows up
```

**Cloud rows** carry the provider's SHA-1 in `sha1`; Plimsoll never downloads to hash. Every local scan computes SHA-1 alongside BLAKE3 in the same read (one pass, so no extra I/O). After each scan, a cloud row with no `hash` takes the BLAKE3 of any local row with the same SHA-1 **and** size; from then on it is an ordinary copy for `copies`, `at-risk` and `retire`. A cloud row with no local twin stays unhashed and counts as its own single copy. A changed provider hash clears the match. `copies` also lists cloud files with the same size but a different hash, which are not counted. Cloud devices get location `cloud`, and each remote counts as its own device.

**Copy count of a file** = number of distinct `device_id`s (not volumes) that hold its hash with `state='ok'`. Two partitions on one disk count as one copy. Hardlinks count once. `gone` and `corrupt` rows don't count. **Files not hashed yet count as the only copy of themselves** (unknown = unsafe). Empty files are never at risk.

**Locations** are set per disk with `plimsoll location VOLUME NAME` (all volumes on that disk share it). Disks with no location all count as one unnamed place, so a `locations = 2` rule flags everything until locations are set.

**Copy rules** live in `~/.config/plimsoll/policy.toml` (`--policy` / `PLIMSOLL_POLICY` to override; 2 copies, 1 location if the file is missing). Unknown keys are an error, so a typo can't silently weaken the policy.

```toml
default = { copies = 2 }           # locations defaults to 1
[[rule]]
glob = "Photos/**"                 # relative to the volume root; * stays in one folder, ** crosses folders
copies = 3
locations = 2                      # at least one copy away from 'home'
[[rule]]
glob = "Scratch/**"
copies = 0                         # never at risk
```

For each path, the **last matching rule wins**, and fields it leaves out come from `default`. `locations` is capped at `copies`, so `copies = 0` needs no location either. When the same content lives at several paths, the **strictest** of their requirements applies to every copy.

---

## 5. Key flows

### 5.1 Volume identity
1. Find the mount in `/proc/self/mountinfo` (longest prefix, bind-mount root honoured), stat its `/dev/*` source to get major:minor, and read the udev database `/run/udev/data/b<maj>:<min>`. Record `ID_FS_UUID` as the volume and `ID_SERIAL` as the device (partitions inherit the disk's serial). This needs no D-Bus and no root; udisks2 is used only from M8, for mount signals.
2. Network mounts and filesystems without a UUID: read or create `.plimsoll-volume` (a UUID plus a label) at the root. If the share is read-only, ask the user to name it, and key it by `host:share`.
3. A volume that turns up at a new mount path is the same volume. Paths are stored relative to the volume root.

### 5.2 Scan (incremental, resumable)
1. Walk in parallel and respect `exclude` globs (defaults: `.cache`, `node_modules`, `.Trash-*`, `$RECYCLE.BIN`, `System Volume Information`).
2. For each file, if (size, mtime_ns, inode) are unchanged and a hash exists, only update `seen_at`. Otherwise mark it for hashing.
3. Hash in a worker pool. Commit every 1,000 rows, so a scan that is interrupted resumes where it stopped.
4. Each scan gets a row in a `scan` table, and `seen_at` holds that scan's id. Only after a walk *completes* do rows under the scanned subtree that weren't seen get `state='gone'`. An interrupted scan never marks anything gone.
- **Fast mode (`--lazy-hash`)**: a metadata-only pass finishes in minutes. A file whose size is unique across the whole ledger is *provably* single-copy without hashing, so only files with colliding sizes get hashed for accounting. A full hash is still needed for verify. `# ponytail: size prefilter; add partial-hash (first+last 64 KiB) stage if size collisions dominate`.
- The first scan of a 4 TB HDD at about 150 MB/s takes about 7.5 h with full hashing. The CLI shows throughput and an ETA.

### 5.3 Accounting queries
- `plimsoll copies <local path|VOLUME:/path|hash>` lists every place a file lives, with its state, location and last-verified date. A local path is hashed on the spot, so it works on files that were never scanned. Exit 1 if below policy, so `copies f && rm f` is safe.
- `plimsoll at-risk [--volume X] [--min-size 1M] [--files]` lists files below their policy, grouped by folder and sorted by size (`--files` for one line each). It ends with how long ago each volume was scanned, because the catalog may be stale. Exit 1 if anything is at risk.
- `plimsoll retire X [--whole-disk]` simulates removing volume X (or every volume on X's disk) and recounts the remaining copies. Another partition of the same disk still counts unless `--whole-disk`. **Exit 0 (safe) only if all of these hold:**
  1. Every file on X still meets its policy, counting **only copies hashed or verified within `--max-age` days** (default 180). A file that meets policy only thanks to older copies is listed separately, with the stale copies named.
  2. X has a **complete, error-free full-volume scan within `--scan-age` days** (default 7). Files added since an older scan would be invisible.
  3. No file on X is unhashed.
  - The requirement is the strictest rule over every path of that content, *including the paths on X*. `corrupt` and `gone` rows on X are ignored, since they are already lost. Each section lists up to 20 files (`--all` for every one).

### 5.4 Verify (bit rot)
- `plimsoll verify PATH [--budget 30m|2h|1h30m] [-j N]` re-hashes files on a mounted, already-scanned volume (or a subfolder of it). Files already marked corrupt go first (has someone restored them?), then the oldest `verified_at`. The budget stops new files from starting; the rest wait for the next run. Exit 1 if anything is corrupt, 2 on read errors.
- Same size and mtime but a different hash → `corrupt`. The **recorded hash is kept** (it is the good content's hash, and how good copies are found). The report names up to 3 good copies, most recently verified first. A hardlink on the same volume shares the bad bytes, so it is never offered as a good copy.
- Different size or mtime → an edit, not rot. The file is re-hashed as a new version.
- Unreadable (EIO) → `corrupt`, plus a hint to check the drive with `smartctl -H`. `# ponytail: read SMART via udisks2 Drive.Ata in M8`.
- A corrupt file that matches its recorded hash again (restored from a good copy) goes back to `ok` and is reported as recovered.
- `at-risk` lists corrupt files that have **no good copy anywhere** as 0 copies, marked `(corrupt)`. `retire` ignores corrupt rows on the volume being retired, since they are already lost.

---

## 6. Platform notes

- **udev database** (`/run/udev/data/b<maj>:<min>`, lines `E:KEY=VALUE`) gives `ID_FS_UUID`, `ID_FS_LABEL`, `ID_FS_TYPE` and `ID_SERIAL` without D-Bus. Disks with no `ID_SERIAL` (some USB enclosures, loop images) fall back to `ID_PART_TABLE_UUID`, which every partition of one disk shares (`pt:<uuid>`). An unpartitioned loop image counts as its own device (`fs:<uuid>`). `# ponytail: should be the backing file's device; fix if people catalog disk images`.
- **exFAT/FAT** have 32-bit volume serials, not UUIDs. udev reports them in `ID_FS_UUID` (for example `1A2B-3C4D`). A collision is possible but rare; the marker file breaks the tie.
- **SMB mounts**: inode numbers are unreliable and mtime precision varies. Use (size, mtime rounded to 2 s) as the change key on `cifs`/`fuse` filesystems. Hashing over gigabit Ethernet is about 110 MB/s, so M10 lets the NAS hash locally.
- **Btrfs/ZFS**: already checksum their blocks. Plimsoll's verify adds the cross-drive view (where a good copy is) but can skip a volume whose `kind` is marked `self-healing`. Reflink copies on one volume are one copy (same device).
- **Phones over USB (M6)**:
  - **Android/MTP**: gvfs mounts phones at `/run/user/$UID/gvfs/mtp:host=<ID_SERIAL>/<storage>/`, all under one FUSE mount with no fs UUID and no stable inode. Volume = `mtp:<host>/<storage>` ("Internal shared storage", SD card); device = the host part, which is the udev `ID_SERIAL`. No marker file is written. Change key = (size, mtime rounded to 2 s); one hashing thread, since MTP serves one request at a time. Measured on a Fairphone 3: ~10 MB/s, 107 files in 2 s. No `--lazy-hash` yet: `# ponytail: add when a phone scan takes too long`.
  - **iPhone/AFC**: same gvfs path, `afc:host=<UDID>/` (camera roll, DCIM). The user has to trust the computer once. `ifuse` mounts are refused because their mountinfo carries no device id. App sandboxes aren't visible, so the first version covers the camera roll only. Untested on a real iPhone.
  - A phone's location is set to `mobile` by default. It counts as a copy but never as an "offsite" copy.
- **Cloud (M7)**: `rclone lsjson -R --hash remote:` gives each provider's native hashes: Google Drive MD5/SHA-1/SHA-256, Backblaze B2 SHA-1, Dropbox `dropbox` hash, OneDrive `quickxor`. On S3, the ETag is an MD5 only for single-part uploads, so multipart objects get no hash and can be matched by size only, which isn't enough to count them. Built: SHA-1 only, which covers Proton Drive, Google Drive, B2 and OneDrive Personal. `# ponytail: md5 (S3 single-part), dropbox and quickxor when a user has those remotes`. Verifying a cloud copy means trusting the provider's hash, because Plimsoll doesn't download files.
- **Flatpak (M9)**: needs `--filesystem=host:ro` (or the portal for each folder) and `--system-talk-name=org.freedesktop.UDisks2`. The CLI ships through cargo/AUR/.deb.

---

## 7. CLI sketch

```
plimsoll scan /run/media/me/Archive2 [--lazy-hash] [--label "Archive 2"]
plimsoll volumes                       # list, last scan/verify, fill, location
plimsoll find 'IMG_2014*.CR2'          # works offline
plimsoll ls Archive2:/Photos/2014
plimsoll copies ~/Pictures/wedding.jpg
plimsoll location Archive2 offsite        # all volumes on that disk
plimsoll at-risk --min-size 1M
plimsoll retire Archive1 [--whole-disk] # exit 0 = safe to wipe
plimsoll verify /run/media/me/Archive2 --budget 2h
plimsoll export Archive2 > archive2.csv   # CSV; omit the volume for all
```

---

## 8. Milestones

| M | Deliverable | Done when |
|---|---|---|
| M1 | Volume identity + scan + SQLite store | Scan a loop-mounted ext4 and exFAT image; a second scan does no hashing; Ctrl-C then resume works |
| M2 | Offline queries: `volumes`, `find`, `ls`, `export` | Unmount the image; find and ls still answer |
| M3 | Copy accounting + policy.toml + `at-risk` | 3 test volumes on 2 fake devices give the expected counts; hardlinks and partitions on one disk count once |
| M4 | `retire` report | Script fixture: retiring a volume with one unique file → exit 1 and that file listed |
| M5 | `verify` + corrupt detection | Flip one byte with `dd` and restore mtime with `touch -r` → reported corrupt, good copy named |
| M6 | Phones over USB: MTP (Android) + AFC (iPhone camera roll) | Scan a real Android phone and an iPhone; unplug and replug → the same volume is recognised and the rescan hashes nothing new. **Done 2026-11-26 for Android (Fairphone 3); iPhone untested.** |
| M7 | Cloud via rclone + SHA-1 matching | Upload 3 files to a test remote → `copies` shows the cloud copy; a different file of the same size shows a size match but no hash match. **Done 2026-11-26 on Proton Drive.** |
| M8 | User daemon: auto-scan on mount, verify budget, desktop notification | Plug in a USB stick → notification "Archive2: 3 files now single-copy". **Done 2026-11-26**: `plimsoll watch` polls `/run/media/$USER`, `/media/$USER` and gvfs phones every 2 s (`# ponytail: udisks2 signals if polling ever costs power`); known volumes get scan + verify `--budget` (default 10m, skipped on phones) in child processes; unknown ones get a "plimsoll scan …" hint and are never auto-catalogued; `notify-send` for the notification; `contrib/plimsoll.service` systemd user unit. |
| M9 | Desktop app (Slint, cross-platform; decided 2026-11-26 over GTK4 so it can run on macOS/Windows): volumes, browser, find, copies, at-risk, retire | Every CLI flow from §7 can be done in the GUI. **M9a done 2026-11-26 on Linux**: `plimsoll-gui` (`--features gui`, femtovg renderer, `rfd` dialogs); scan/verify run as `plimsoll` child processes; reports reuse the CLI text in a monospace pane (replaced 2026-12-23 by a copy map and native tables, `src/map.rs`). Driven through Xephyr + XTest. CSV export dialog untested. |
| M9b | Port volume identity to macOS (DiskArbitration) and Windows (volume GUID + disk serial); watcher mount dirs per OS | The app catalogs and recognises an external drive on macOS and Windows |
| M10 | NAS agent: static musl binary, `scan --emit` bundle, `import` | Hash 100 GB on the NAS; the import on the desktop matches a scan over the network mount. **Done 2026-11-26** (scaled down: 286 MB on an ext4 loop "NAS", shared over WebDAV via `rclone serve` + gvfs): the agent is plain `plimsoll` built with `cargo zigbuild` for x86_64/aarch64 musl (4.9/4.4 MB, static); the "bundle" is the agent's own ledger (`SHARE/.plimsoll-ledger.db`, keeps rescans incremental); `scan --volume-root` writes a marker so the share is one volume on both sides; `import` takes the newer side per volume and the NAS disk as device; the desktop scan over the network mount then hashed 0 files. Guide: `contrib/nas-agent.md`. |

---

## 9. Risks

| Risk | Mitigation |
|---|---|
| False "safe to wipe" → data loss | Read-only, so Plimsoll never deletes. Retire requires verified copies and prints how fresh each catalog is. Exit codes are conservative: when unsure, not safe. |
| First full hash takes many hours | Lazy-hash mode, resumable batches, a verify budget, NAS agent |
| Volume identity breaks (reformat, cloned drive with the same UUID) | Same UUID on a different device serial → ask the user; marker file as a second key |
| Catalog DB lost | `plimsoll export` plus an optional copy of the DB onto each scanned backup volume (as RotGuard does) |
| Katalog adds copy accounting | Focus on what's different: failure domains, policies, retire, verify scheduling, daemon |

---

## 10. Open questions
1. ~~Name~~: decided (2026-11-25). **Plimsoll** (free on crates.io and Flathub). A ship's Plimsoll line marks its safe load limit, like copy rules mark safe storage.
2. ~~Phones~~: decided (2026-11-25). USB first (M6); Android helper app only later, if MTP turns out too slow.
3. ~~Cloud~~: decided (2026-11-25). Store the provider hash (SHA-1 column, M7); never download files to hash them.

---

## 11. Sources (Nov 2026)
- Gap analysis: `00-file-management-gaps.md`
- rclone hashes per provider: https://rclone.org/overview/#features ; `lsjson --hash`: https://rclone.org/commands/rclone_lsjson/
- libimobiledevice / ifuse: https://libimobiledevice.org/
- Katalog: https://github.com/StephaneCouturier/Katalog , https://www.linuxlinks.com/katalog-manage-catalogs-disks-files/
- Tusk (copy tracking, BLAKE3, delete blocking, 100k cap): https://tuskbackup.com/blog/track-files-across-external-drives-mac
- Catalogs: https://diskcatalogmaker.com/ , https://www.wincatalog.com/duplicate-file-finder.html , https://github.com/deadc0de6/catcli , https://www.newsshooter.com/2026/02/24/offline-files-macos-app-that-indexes-external-drives/
- Duplicates across drives: https://www.makeuseof.com/file-hunter-search-external-drives-offline/
- Bit rot: https://github.com/TheBluWiz/RotByte , https://github.com/Mwyann/RotGuard , https://github.com/MocchiKon/Checksoomer
- udisks2 D-Bus API: https://storaged.org/doc/udisks2-api/latest/
