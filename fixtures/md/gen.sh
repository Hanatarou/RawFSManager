#!/usr/bin/env bash
# Builds fixtures/md/md-images.tar.xz: the members and manifests of every mdadm
# array the tests read (see README.md).
#
# Needs root, loop devices, mdadm and mke2fs, and a Linux kernel with the md
# personalities (raid0/1/10/456) built or loaded. The `linear` personality was
# removed in Linux 6.8: run `ONLY=linear-12` on a kernel up to 6.7 to make it
# (we used the Ubuntu mainline 6.7.5 build). Everything else was made on
# Ubuntu 6.8.0-100 in a qemu VM that shares the host root over 9p.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
W="${MD_WORK:-$ROOT/.base-work/md}"
mkdir -p "$W/md"
bash "$ROOT/tools/make_md_linux.sh" "$W/md"
cd "$W"
"$ROOT/tools/pack_fixture.sh" "$W" md md-images.tar.xz $(ls md | sed 's#^#md/#')
