# Plimsoll

**Know where every copy of every file is.** Plimsoll keeps an offline ledger of every file on
every drive you own (external disks, phones, NAS shares, cloud remotes), keyed by content
(BLAKE3). It answers:

- *Where are the copies of this file?* Even with the drives unplugged.
- *Which files exist only once?* Copy policies per folder ("photos: 3 copies, 2 places").
- *Can I wipe this old drive?* Only "yes" if every file keeps its required copies elsewhere, recently verified.
- *Has anything rotted?* Re-reads files on a time budget and names a good copy to restore from.

Plimsoll is read-only: it never changes, moves or deletes your files. It audits copies;
restic, Borg, rsync and Syncthing make them.

![Retire check](data/screenshots/retire.png)

## Install

- **Debian/Ubuntu/Mint**: `plimsoll_*.deb` from [Releases](https://github.com/fagostini/plimsoll/releases).
- **Flatpak**: `io.github.fagostini.Plimsoll.flatpak` from Releases, then `flatpak install ./io.github.fagostini.Plimsoll.flatpak`.
- **Static CLI** (any Linux, incl. NAS): `plimsoll-x86_64-linux-musl` / `plimsoll-aarch64-linux-musl` from Releases.
- **From source**: `cargo install --path .` (CLI only) or `cargo install --path . --features gui` (CLI + `plimsoll-gui`).

## Use

```sh
plimsoll scan /media/me/Archive2 --label Archive2   # catalog a drive (resumable)
plimsoll scan /media/me/Archive2 --hidden           # include dot-files (skipped by default; remembered per drive; retire needs it)
plimsoll scan "/run/user/1000/gvfs/mtp:host=…/Internal shared storage"   # an Android phone over USB
plimsoll scan gdrive:Photos                          # an rclone remote: lists provider hashes, never downloads
plimsoll volumes                                     # what's catalogued
plimsoll find 'IMG_2014*.CR2'                        # works with drives unplugged
plimsoll ls Archive2:/Photos/2014
plimsoll copies ~/Pictures/wedding.jpg               # exit 1 if below policy
plimsoll location Archive2 offsite
plimsoll at-risk --min-size 1M                       # files below policy, largest folders first
plimsoll retire Archive1                             # exit 0 only if safe to wipe
plimsoll verify /media/me/Archive2 --budget 2h       # catch silent corruption
plimsoll export Archive2 > archive2.csv
plimsoll watch                                       # on plug-in, ask, then rescan + verify
```

The desktop app (`plimsoll-gui`) covers the same flows.

**Copy policy**: `~/.config/plimsoll/policy.toml` (default: 2 copies everywhere).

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

**Scan on plug-in**: `systemctl --user enable --now plimsoll` (installed by the .deb). Each plugged-in drive gets a notification; nothing is scanned unless you click it.

**NAS**: run the static binary on the NAS and import its ledger; see [contrib/nas-agent.md](contrib/nas-agent.md).

## Status

Linux only for now (drive identity uses `/proc/self/mountinfo` and udev). The app is built
with [Slint](https://slint.dev) so macOS and Windows can follow.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
