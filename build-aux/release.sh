#!/bin/sh
# Build every release artifact into dist/: .deb, Flatpak bundle, static CLIs, SHA256SUMS.
# Needs: cargo-deb, cargo-zigbuild + zig, flatpak-builder with org.freedesktop.Sdk//26.08
# and its rust-stable extension. Then: gh release create vX.Y.Z dist/*
set -eu
cd "$(dirname "$0")/.."
v=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
rm -rf dist && mkdir dist
# Panic locations embed source paths; keep the builder's home dir out of published binaries.
export RUSTFLAGS="--remap-path-prefix=$HOME=/build"

cargo build --release --features gui
cargo deb --no-build -o dist/

for arch in x86_64 aarch64; do
    cargo zigbuild --release --target "$arch-unknown-linux-musl" --bin plimsoll
    cp "target/$arch-unknown-linux-musl/release/plimsoll" "dist/plimsoll-$v-$arch-linux-musl"
done

python3 build-aux/flatpak/cargo-sources.py Cargo.lock > build-aux/flatpak/cargo-sources.json
(cd build-aux/flatpak &&
    flatpak-builder --user --force-clean --disable-rofiles-fuse --repo=repo build io.github.fagostini.Plimsoll.yml &&
    flatpak build-bundle repo "../../dist/io.github.fagostini.Plimsoll-$v.flatpak" io.github.fagostini.Plimsoll \
        --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo)

(cd dist && sha256sum -- * > SHA256SUMS)
ls -la dist
