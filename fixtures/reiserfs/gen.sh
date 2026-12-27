#!/usr/bin/env bash
# Builds fixtures/reiserfs/reiserfs-images.tar.xz (see README.md).
# Needs root, loop devices, reiserfsprogs, attr, acl and a Linux kernel with the reiserfs
# driver (kernel up to 6.12). For the 3.5 volume the driver must carry
# tools/reiserfs_is_leaf.patch (README.md says why): build it out of tree from the
# sources of the running kernel (fs/reiserfs) against its headers and pass it as
# REISERFS_KO. We ran it in a qemu VM (Ubuntu mainline 5.15.150 kernel) that shares the
# host root over 9p, with the work area on a tmpfs.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
W="${REISERFS_WORK:-$ROOT/.base-work/reiserfs}"; mkdir -p "$W"
OUT="$W" bash "$ROOT/tools/make_reiserfs_linux.sh"
cd "$W"
source "$ROOT/tools/par.sh"
judge() { echo Yes | reiserfsck --check -q "reiserfs-$1.img" | tail -2; }
for n in a b; do par judge "$n"; done
par_wait
"$ROOT/tools/pack_fixture.sh" "$W" reiserfs reiserfs-images.tar.xz \
  $(for n in a b; do echo reiserfs-$n.img reiserfs-$n.manifest reiserfs-$n.dirs reiserfs-$n.links; done)
