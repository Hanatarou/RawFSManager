#!/usr/bin/env bash
# Builds the HFS+ deleted-file fixtures and checks every image with fsck.hfsplus.
# Output: ${RAWFS_FIXTURES_OUT:-target/images}/undelete-hfsplus/ (hfsplus-undelete-images.tar.xz, MANIFEST.sha256)
#
#   hfsj-clean  hfsj-fill   macOS, Journaled HFS+: files, a tree and 150 small files
#                           deleted; "fill": the free space then written until full
#   hfs-clean   hfsx-clean  macOS, HFS+ without journal / case-sensitive HFS+
#   hfsj-ovf    macOS, Journaled HFS+: files of 12 to 150 extents (the extents overflow file), a fragmented resource fork
#   hfsj-attr   macOS, Journaled HFS+: extended attributes (also one of 40 000 bytes), decmpfs inline and resource fork
#   lx-clean    lx-fill     Linux kernel hfsplus driver, no journal
#   lx-ovf      lx-attr     the same two themes on the Linux driver (it erases the overflow records and the files with attributes)
# Manifest: `D|K<TAB>path<TAB>size<TAB>sha256` (D deleted afterwards, K kept).
# The macOS scripts run on a GitHub macOS runner (.github/workflows/macos.yml).
# Needs: tools/undel_mac_images.sh (gh), the Linux VM runner (tools/undel_hfs_linux.sh
# through $RAWFS_WORK/vm2/vmq.sh), fsck.hfsplus, python3.
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-hfsplus}"
export BASE_TOOLS="${BASE_TOOLS:-$ROOT/tools/base}"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-hfsplus"
source "$ROOT/tools/par.sh"
rm -rf "$OUT"; mkdir -p "$OUT/data" "$OUT/lx" "$OUT/mac" "$OUT/mac2" "$DEST"
# the macOS runner and the Linux VM work side by side; the two macOS runs one after
# the other (each call finds its own run as the newest of the workflow)
mac_part() {
"$ROOT/tools/undel_mac_images.sh" "$OUT/mac"
SCRIPT=undel_make_mac2.sh "$ROOT/tools/undel_mac_images.sh" "$OUT/mac2"
for n in hfsj-clean hfsj-fill hfs-clean hfsx-clean; do cp --sparse=always "$OUT/mac/$n".* "$OUT/"; done
for n in hfsj-ovf hfsj-attr; do cp --sparse=always "$OUT/mac2/$n".* "$OUT/"; done
}
lx_part() {
python3 -I - "$OUT/data" <<'PY'
import os, sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob
files = {"small": 3000, "mid": 70000, "big": 1500000, "k1": 20000, "tail": 5000,
         "t0": 5000, "t1": 9000, "t2": 200000, "fillblob": 1000000, "empty": 0, "fragsrc": 3276800, "spacer": 1228800}
for i in range(40):
    files["e%03d" % i] = 300 + 37 * i
for n, s in files.items():
    open(os.path.join(sys.argv[1], n), "wb").write(blob(n, s))
PY
printf 'export DATA=%s WORK=%s\nexec sh %s\n' "$OUT/data" "$OUT/lx" "$ROOT/tools/undel_hfs_linux.sh" > "$OUT/lxjob.sh"
$RAWFS_WORK/vm2/vmq.sh "$OUT/lxjob.sh"
cp --sparse=always "$OUT"/lx/lx-*.img "$OUT"/lx/lx-*.manifest "$OUT/"
}
PAR=2   # both mostly wait for a runner or a VM
par mac_part
par lx_part
par_wait
cd "$OUT"
judge() { fsck.hfsplus -fn "$1" | tee "${1%.img}.fsck" | tail -1; }
PAR="$(nproc)"
for f in *.img; do par judge "$f"; done
par_wait
tar --sort=name --mtime='2026-01-01 00:00Z' --owner=0 --group=0 --numeric-owner --transform 's,^,undelete-hfsplus/,' -cf - *.img *.manifest *.fsck *.verify \
    | xz -9e -T1 > "$DEST/hfsplus-undelete-images.tar.xz"
{
    for f in *.img *.manifest; do sha256sum "$f"; done
    (cd "$DEST" && sha256sum hfsplus-undelete-images.tar.xz)
} > "$DEST/MANIFEST.sha256"
