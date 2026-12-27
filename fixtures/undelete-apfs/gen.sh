#!/usr/bin/env bash
# Builds the APFS deleted-file fixtures with real macOS (a GitHub macOS runner):
# files are written, deleted by the system, the disk image detached and copied.
# Output: ${RAWFS_FIXTURES_OUT:-target/images}/undelete-apfs/ (apfs-undelete-images.tar.xz, MANIFEST.sha256)
#
#   apfs-clean  files, a tree, 150 small files, a clone, a compressed file, a
#               sparse file, a file with an extended attribute deleted
#   apfs-fill   the same, then the free space written until the volume is full
#   apfs-fq0 apfs-fq1 apfs-fq3 apfs-fqw   big and small files removed last, the container detached at once:
#               what the free queue of the space manager holds (fq0 after a sync, fq1 removed over several
#               transactions, fq3 without a sync, fqw then written until full)
# Manifest: `D|K<TAB>path<TAB>size<TAB>sha256` (D deleted afterwards, K kept).
# The snapshot tests read fixtures/apfs-snap.img (made by the Linux apfs driver
# with snapshots); a macOS runner is not allowed to create snapshots (see README).
# The macOS scripts run on a GitHub macOS runner (.github/workflows/macos.yml).
# Needs: tools/undel_mac_images.sh (gh), python3.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-apfs}"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-apfs"
rm -rf "$OUT"; mkdir -p "$OUT/mac" "$OUT/mac2" "$DEST"
# one after the other: each call finds its own run as the newest of the workflow
"$ROOT/tools/undel_mac_images.sh" "$OUT/mac"
SCRIPT=undel_make_mac2.sh "$ROOT/tools/undel_mac_images.sh" "$OUT/mac2"
for n in apfs-clean apfs-fill; do cp --sparse=always "$OUT/mac/$n".* "$OUT/"; done
for n in apfs-fq0 apfs-fq1 apfs-fq3 apfs-fqw; do cp --sparse=always "$OUT/mac2/$n".* "$OUT/"; done
cd "$OUT"
tar --sort=name --mtime='2026-01-01 00:00Z' --owner=0 --group=0 --numeric-owner --transform 's,^,undelete-apfs/,' -cf - apfs-*.img apfs-*.manifest apfs-*.verify \
    | xz -9e -T1 > "$DEST/apfs-undelete-images.tar.xz"
{
    for f in apfs-*.img apfs-*.manifest; do sha256sum "$f"; done
    (cd "$DEST" && sha256sum apfs-undelete-images.tar.xz)
} > "$DEST/MANIFEST.sha256"
