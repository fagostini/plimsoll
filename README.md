<div align="center">

<img src="data/io.github.fagostini.Plimsoll.svg" alt="Plimsoll icon" width="112">

# Plimsoll

**Know where every copy of every file is.**

[![Release](https://img.shields.io/github/v/release/fagostini/plimsoll?include_prereleases&sort=semver)](https://github.com/fagostini/plimsoll/releases)
[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue)](LICENSE)
![Platform: Linux](https://img.shields.io/badge/platform-Linux-informational)
![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange)

<img src="data/screenshots/map.png" alt="The copy map: folders against drives" width="720">

</div>

Plimsoll keeps an offline ledger of every file on every drive you own (external disks, phones,
NAS shares, cloud remotes), keyed by content (BLAKE3). It answers:

| Question | How |
|---|---|
| 📍 *Where are the copies of this file?* | Even with the drives unplugged. |
| ⚠️ *Which files exist only once?* | Copy policies per folder ("photos: 3 copies, 2 places"). |
| 🧹 *Can I wipe this old drive?* | Only "yes" if every file keeps its required copies elsewhere, recently verified. |
| 🩺 *Has anything rotted?* | Re-reads files on a time budget and names a good copy to restore from. |

> [!NOTE]
> Plimsoll is **read-only**: it never changes, moves or deletes your files. It audits copies;
> restic, Borg, rsync and Syncthing make them.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="data/screenshots/map.png" alt="Copy map"><br><sub><b>All drives</b>: your folders against your drives. Yellow is below your copy policy.</sub></td>
    <td width="50%"><img src="data/screenshots/drive.png" alt="One drive"><br><sub><b>One drive</b>: browse it unplugged and see every copy of a file.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="data/screenshots/at-risk.png" alt="Files below policy"><br><sub><b>Below policy</b>: only the files with too few copies.</sub></td>
    <td width="50%"><img src="data/screenshots/wipe.png" alt="If I wipe it?"><br><sub><b>If I wipe it?</b>: what would be lost, before you do it.</sub></td>
  </tr>
</table>

## Install

| Platform | Get it |
|---|---|
| **Debian / Ubuntu / Mint** | `plimsoll_*.deb` from [Releases](https://github.com/fagostini/plimsoll/releases) |
| **Flatpak** | `io.github.fagostini.Plimsoll.flatpak` from Releases, then `flatpak install ./io.github.fagostini.Plimsoll.flatpak` |
| **Static CLI** (any Linux, incl. NAS) | `plimsoll-x86_64-linux-musl` / `plimsoll-aarch64-linux-musl` from Releases |
| **From source** | `cargo install --path .` (CLI only) or `cargo install --path . --features gui` (CLI + `plimsoll-gui`) |

## Use

```sh
plimsoll scan /media/me/Archive2 --label Archive2   # catalog a drive (resumable)
plimsoll scan /media/me/Archive2 --hidden           # include dot-files (skipped by default; remembered per drive; retire needs it)
plimsoll scan "/run/user/1000/gvfs/mtp:host=…/Internal shared storage"   # an Android phone over USB
plimsoll scan gdrive:Photos                          # an rclone remote: lists provider hashes, never downloads
plimsoll volumes                                     # what's catalogued; "incomplete" = last scan was interrupted
plimsoll find 'IMG_2014*.CR2'                        # works with drives unplugged
plimsoll ls Archive2:/Photos/2014
plimsoll copies ~/Pictures/wedding.jpg               # exit 1 if below policy
plimsoll location Archive2 offsite
plimsoll tag taxes Laptop:/Documents/Taxes            # tag by content: follows every copy, on any drive
plimsoll tags taxes                                  # every copy; flags tagged files with no copy left
plimsoll at-risk --min-size 1M                       # files below policy, largest folders first
plimsoll copy-at-risk /media/me/Backup/rescued      # copy them from plugged-in drives, checked and catalogued (asks first)
plimsoll retire Archive1                             # exit 0 only if safe to wipe
plimsoll verify /media/me/Archive2 --budget 2h       # catch silent corruption
plimsoll export Archive2 > archive2.csv
plimsoll scan /media/me/Archive2 --no-hidden        # stop cataloguing dot-files; ones already listed are marked gone
plimsoll forget Archive1                             # drop a wiped or mistaken volume from the ledger (drive untouched)
plimsoll watch                                       # on plug-in, ask, then rescan + verify
```

The desktop app (`plimsoll-gui`) covers the same flows. It opens on a map of your folders
against your drives, counting each file once even if drives keep it under different folders;
pick a drive, a search or a tag for the files themselves. A running scan or verify can be
stopped at any time (Ctrl+C on the CLI, **Stop** in the app); nothing is lost, and the next
scan of that drive picks up where it left off.

### Parallel scans

Scan several drives at once by running one `plimsoll scan` per drive in separate terminals;
they share the ledger safely. It only pays off when the drives don't share bandwidth: check
`lsusb -t`, where drives under different `Bus` numbers read in parallel and drives on one bus
or hub split it. Two partitions of one disk are slower in parallel than one after the other.
A scan started while another is running prints a reminder. The app and `plimsoll watch` still
run one job at a time.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Done; nothing wrong |
| 1 | A negative answer: corrupt files (`verify`), below policy (`copies`, `at-risk`), not safe to wipe (`retire`), no match (`find`, `tags NAME`) |
| 2 | Done, but some files couldn't be read (`scan`, `verify`) or copied (`copy-at-risk`); also bad command-line arguments |
| 3 | The command failed (see the error message) |

### Copy policy

`~/.config/plimsoll/policy.toml` (default: 2 copies everywhere).

```toml
[default]
copies = 2

[[rule]]
glob = "**/Photos/**"
copies = 3
locations = 2      # on disks kept in at least 2 different places

[[rule]]
glob = "**/node_modules/**"
copies = 0
```

A copy is counted once per physical disk: hardlinks, duplicates and other partitions of the
same disk don't add safety.

### Scan on plug-in

`systemctl --user enable --now plimsoll` (installed by the .deb). Each plugged-in drive gets a
notification; nothing is scanned unless you click it.

### NAS

Run the static binary on the NAS and import its ledger; see [contrib/nas-agent.md](contrib/nas-agent.md).

## Status

Linux only for now (drive identity uses `/proc/self/mountinfo` and udev). The app is built
with [Slint](https://slint.dev) so macOS and Windows can follow.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
