#!/usr/bin/env bash
# Builds fixtures/lvm_cow/lvm_cow-images.tar.xz (see README.md). Needs root, loop devices, a kernel with
# dm-snapshot, dm-cache, dm-writecache (and dm-integrity for the last case), lvm2, e2fsprogs and python3.
# We ran it in a qemu VM (Ubuntu 6.8.0-100 kernel) sharing the host root over 9p.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
W="${LVM_WORK:-$ROOT/.base-work/lvm_cow}"; mkdir -p "$W/lvm_cow"
OUT="$W/lvm_cow" bash "$ROOT/tools/make_lvm_cow_fixtures.sh"
"$ROOT/tools/pack_fixture.sh" "$W" lvm_cow lvm_cow-images.tar.xz $(cd "$W" && ls lvm_cow | sed 's#^#lvm_cow/#')
