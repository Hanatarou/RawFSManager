#!/usr/bin/env bash
# Builds fixtures/vdo/vdo-images.tar.xz (see README.md). Needs root, loop devices and a kernel with
# dm-vdo (CONFIG_DM_VDO, >= 6.9) plus lvm2 (2.03.16 or later with the vdo segment type), the user-space
# vdoformat/vdostats/vdoaudit (https://github.com/dm-vdo/vdo: `make`, install the binaries to /usr/bin),
# e2fsprogs and python3. We ran it in a qemu VM (mainline Ubuntu 6.19.14 kernel, 3 GB RAM, no udev) that
# shares the host root over 9p (tools/vm2/README.md); the work area is a tmpfs inside the guest, and the
# script tells lvm to create the device nodes itself (activation/udev_sync and udev_rules off).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
W="${VDO_OUT:-$ROOT/.base-work/vdo}"; mkdir -p "$W/vdo"
# WORK must hold one sparse 3.4 GB image: on a tmpfs (the guest's /mnt/w)
OUT="$W/vdo" WORK="${VDO_WORK:-/dev/shm}" bash "$ROOT/tools/make_vdo_fixtures.sh"
ls "$W"/vdo/* >/dev/null 2>&1 || { echo "no vdo images were made" >&2; exit 1; }
"$ROOT/tools/pack_fixture.sh" "$W" vdo vdo-images.tar.xz $(cd "$W" && ls vdo | sed 's#^#vdo/#')
