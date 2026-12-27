#!/bin/bash
# make_test_images_apfs_multi.sh — a TWO-VOLUME APFS container ("VolOne" + "Second"),
# 600 MiB sparse: ${RAWFS_FIXTURES_OUT:-target/images}/apfs-multi.img.
# mkapfs makes one volume only; tools/mkapfs-2vol.patch (GPL-2.0, like
# apfsprogs) puts a second volume next to the first. apfsck -w judges it.
# Needs apfsprogs built in $RAWFS_WORK/ref/apfs/apfsprogs.
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -eo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/make_test_images_common.sh"
recipe_out
SRC=$RAWFS_WORK/ref/apfs/apfsprogs/mkapfs
# the patched mkapfs is built once for each version of its sources and patch
KEY=$({ cat "$HERE/mkapfs-2vol.patch"; cd "$SRC/.." && find mkapfs lib include -type f \( -name '*.[ch]' -o -name Makefile \) -print0 | sort -z | xargs -0 cat; } | sha256sum | cut -c1-16)
BIN=$RAWFS_WORK/ref/mkapfs2-cache/$KEY/mkapfs
if [ ! -x "$BIN" ]; then
  W=$(mktemp -d /tmp/mkapfs2.XXXXXX)
  cp -r "$SRC"/. "$W/"
  # the patch is relative to apfsprogs/mkapfs vs mkapfs2
  (cd "$W" && patch -p2 -s < "$HERE/mkapfs-2vol.patch")
  sed -i "s|LIBDIR = ../lib|LIBDIR = $RAWFS_WORK/ref/apfs/apfsprogs/lib|; s|-I\$(CURDIR)/../include|-I$RAWFS_WORK/ref/apfs/apfsprogs/include|" "$W/Makefile"
  (cd "$W" && make >/dev/null)
  mkdir -p "$(dirname "$BIN")"
  cp "$W/mkapfs" "$BIN"
  rm -rf "${W:?}"
fi
rm -f "${OUT:?}/apfs-multi.img"
truncate -s 600M "$OUT/apfs-multi.img"
"$BIN" -L VolOne "$OUT/apfs-multi.img"
$RAWFS_WORK/ref/apfs/apfsprogs/apfsck/apfsck -w "$OUT/apfs-multi.img"
