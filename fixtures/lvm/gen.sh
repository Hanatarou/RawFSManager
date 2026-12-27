#!/usr/bin/env bash
# Builds fixtures/lvm/lvm-images.tar.xz (see README.md). Needs root, loop devices and
# a kernel with device-mapper (dm-mirror, dm-raid, dm-thin-pool) plus lvm2, e2fsprogs
# and python3. We ran it in a qemu VM (Ubuntu 6.8.0-100 kernel) that shares the host
# root over 9p; there is no udev there, so the script tells lvm to create the device
# nodes itself (activation/udev_sync and udev_rules off).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
W="${LVM_WORK:-$ROOT/.base-work/lvm}"; mkdir -p "$W/lvm"
OUT="$W/lvm" bash "$ROOT/tools/make_lvm_fixtures.sh"
"$ROOT/tools/pack_fixture.sh" "$W" lvm lvm-images.tar.xz $(cd "$W" && ls lvm | sed 's#^#lvm/#')
