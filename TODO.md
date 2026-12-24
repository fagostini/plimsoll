# TODO

Pending work after v0.1.0 (2026-11-26). The original spec is in [docs/SPEC.md](docs/SPEC.md).

## Milestones

- [ ] **M9b: macOS and Windows port.** Deferred until a Mac or Windows test machine is available.
  - [ ] Volume identity: DiskArbitration on macOS; volume GUID + disk serial on Windows (today: `/proc/self/mountinfo` + `/run/udev/data`)
  - [ ] `watch`: per-OS mount locations (`/Volumes`, drive letters)
  - [ ] Phones: no gvfs on macOS/Windows; decide MTP/AFC access per OS
  - [ ] Release artifacts for macOS (.dmg/.app) and Windows (.msi/.zip)

## Distribution

- [ ] **Flathub submission**: switch the manifest source from `type: dir` to the git tag, regenerate `cargo-sources.json`, open a PR to flathub/flathub
- [ ] **AUR** package (`plimsoll` / `plimsoll-bin`)
- [x] Test-installed the .deb on clean Ubuntu 24.04 (podman, 2026-12-01): installs, CLI works, GUI libs resolve, removes clean
- [ ] Wider .deb compatibility: it needs glibc 2.39 (Ubuntu 24.04+); build on an older base if older distros matter
- [ ] Optional: CI that runs `build-aux/release.sh` on tags (other projects have none either)

## Untested on real hardware

- [ ] iPhone camera roll over gvfs AFC (code is in, no iPhone tested)
- [ ] Real NAS: static aarch64/x86_64 agent on a NAS, big share (spec asks for 100 GB; tested with 286 MB)
- [ ] SMB network share (tested over WebDAV only; local Samba refused guest access)
- [ ] GUI file dialogs: Choose… (folder picker) and Export CSV… (save dialog)

## Features deferred on purpose (`ponytail:` notes in code)

- [ ] Lazy hashing for phones (`--lazy-hash`), if a large photo library makes phone scans too slow
- [ ] Cloud hashes beyond SHA-1: MD5 (S3), Dropbox, QuickXor (OneDrive Business); maybe an `alt_hash` table
- [ ] Two rclone remotes on the same cloud account count as two devices
- [ ] `watch` polls every 2 s; switch to udisks2 D-Bus signals if polling costs power
- [ ] `find` is a full table scan; add an FTS5 trigram index if it gets slow on millions of files
- [x] GUI: copy map over all drives, native tables (wipe details, scan and copy output are still CLI text)
- [ ] Drive lists and searches judge a file by the rule for its own path; the map, at-risk and retire take the strictest rule over every copy's path
- [ ] At the next release: point the metainfo screenshot at `map.png` (retire.png is gone after v0.2.0)
- [ ] Flatpak can't do rclone remotes, `watch` or `--volume-root` (need host binaries or write access)

## Later ideas (from the spec and the gap note)

- [ ] Android helper app (Flutter, could reuse Hearth code): faster than MTP, real mtimes, scanning over Wi-Fi. Only if MTP proves too slow or flaky
- [x] "Make another copy": `copy-at-risk DEST` (CLI, and At risk tab in the app). No free-space check up front
- [x] Tags stored by content hash, so they follow files across copies (gap #4)
- [ ] Content search on unplugged drives: full-text or embeddings in the catalog (gap #6)

## Housekeeping

- [x] Clippy clean (type aliases for two row tuples, let-chain in `volume.rs`)
