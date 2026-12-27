#!/usr/bin/env bash
# Builds fixtures/romfs/romfs-images.tar.xz (romfs-a.img, .manifest, .dirs). Needs genromfs and python3.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
W="${ROMFS_WORK:-$ROOT/.base-work/romfs}"; mkdir -p "$W"
OUT="$W" BASE_TOOLS="$ROOT/tools/base" bash "$ROOT/tools/make_romfs_linux.sh"
"$ROOT/tools/pack_fixture.sh" "$W" romfs romfs-images.tar.xz romfs-a.img romfs-a.manifest romfs-a.dirs
