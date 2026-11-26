#!/usr/bin/env python3
"""Cargo.lock -> cargo-sources.json, so flatpak-builder can vendor crates offline.

Usage: build-aux/flatpak/cargo-sources.py Cargo.lock > build-aux/flatpak/cargo-sources.json
Rerun after every Cargo.lock change.
"""
# ponytail: crates.io sources only; git dependencies fail loudly. Switch to
# flatpak-builder-tools' flatpak-cargo-generator.py if one is ever added.
import json, sys, tomllib

CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"

lock = tomllib.load(open(sys.argv[1], "rb"))
out = []
for p in lock["package"]:
    src = p.get("source")
    if src is None:
        continue  # workspace member
    if src != CRATES_IO:
        sys.exit(f"unsupported source for {p['name']}: {src}")
    name, ver, sha = p["name"], p["version"], p["checksum"]
    dest = f"cargo/vendor/{name}-{ver}"
    out.append({"type": "archive", "archive-type": "tar-gzip",
                "url": f"https://static.crates.io/crates/{name}/{name}-{ver}.crate",
                "sha256": sha, "dest": dest})
    out.append({"type": "inline", "contents": json.dumps({"package": sha, "files": {}}),
                "dest": dest, "dest-filename": ".cargo-checksum.json"})
out.append({"type": "inline", "dest": "cargo", "dest-filename": "config.toml", "contents":
            '[source.vendored-sources]\ndirectory = "cargo/vendor"\n\n'
            '[source.crates-io]\nreplace-with = "vendored-sources"\n'})
json.dump(out, sys.stdout, indent=1)
print()
