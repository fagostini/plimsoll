# Plimsoll on a NAS

Hashing a share over the network is slow (SMB, WebDAV, NFS). Run Plimsoll on the NAS
itself: hashing happens next to the disks, and the desktop only imports the result.

## Build (on the desktop)

Static binaries, no libc needed on the NAS:

```sh
uv tool install ziglang        # or any zig >= 0.13 on PATH
cargo install cargo-zigbuild
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo zigbuild --release --target x86_64-unknown-linux-musl    # Intel/AMD NAS
cargo zigbuild --release --target aarch64-unknown-linux-musl   # ARM NAS (most 2-bay boxes)
```

Copy `target/<target>/release/plimsoll` to the NAS, e.g. `/volume1/homes/me/bin/plimsoll`.

## On the NAS (once, then from its scheduler, e.g. nightly)

```sh
export PLIMSOLL_DB=/volume1/photos/.plimsoll-ledger.db   # inside the share, so the desktop can read it
plimsoll scan /volume1/photos --volume-root --label "NAS photos"   # first time
plimsoll scan /volume1/photos && plimsoll verify /volume1/photos --budget 1h   # nightly
```

`--volume-root` writes `/volume1/photos/.plimsoll-volume`. That marker makes the share a
volume of its own, so the NAS and a network mount of the share agree on its identity and
paths. The ledger file and the marker are skipped by scans.

## On the desktop

```sh
plimsoll import /mnt/nas/photos/.plimsoll-ledger.db   # or the gvfs path of the share
plimsoll scan /mnt/nas/photos                          # optional: hashes nothing if the import is current
```

The import replaces the desktop's catalog of that share whenever the NAS has the newer
scan, and records the NAS's real disk as the device (a network mount can't see it).
Import while the NAS isn't scanning: the file is opened read-only as a snapshot.
