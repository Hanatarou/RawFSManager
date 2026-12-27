#!/usr/bin/env bash
# Builds the F2FS images of the deleted-file tests inside the Linux VM, so
# every image is one the kernel's own F2FS driver made and fsck.f2fs accepts.
#
#   ${RAWFS_FIXTURES_OUT:-target/images}/undelete-f2fs/undelete-f2fs.tar.xz
#                                                 the images and manifests,
#                                                 names relative to fixtures/
#   MANIFEST.sha256, next to it                   SHA-256 of every file packed
#
# Usage: fixtures/undelete-f2fs/gen.sh      (run it only to rebuild the base on
# purpose; the tests never generate an image). Needs tools/linux_vm_job.sh (or
# LINUX_JOB=...), mkfs.f2fs, f2fs_io and python3 in the VM, and xz here.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-f2fs}"
JOB="${LINUX_JOB:-$ROOT/tools/linux_vm_job.sh}"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-f2fs"
source "$ROOT/tools/par.sh"
if [ "${1:-}" = "--guest" ]; then
    # in the VM: the scenarios side by side (each has its own image and mount point)
    OUT=$2
    one() { python3 "$HERE/gen_guest.py" "$OUT" "$ROOT" "$1" > "$OUT/gen-$1.part" 2>&1; }
    names="clean oldcp sync2 nosync over many comp enc orphan"
    for s in $names; do par one "$s"; done
    rc=0; par_wait || rc=1
    for s in $names; do cat "$OUT/gen-$s.part"; rm -f "$OUT/gen-$s.part"; done
    exit "$rc"
fi
mkdir -p "$OUT" "$DEST"
GUEST="$(mktemp /tmp/undel-f2fs-guest-XXXXXX.sh)"
cat > "$GUEST" <<EOF
bash "$HERE/gen.sh" --guest "$OUT" 2>&1
EOF
"$JOB" "$GUEST" | tee "$OUT/gen.log"
rm -f "$GUEST"
cd "$OUT"
judge() { fsck.f2fs -f --dry-run "$1" > /dev/null 2>&1 || { echo "fsck.f2fs rejects $1" >&2; exit 1; }; }
for f in undel-f2fs-*.img; do par judge "$f"; done
par_wait
tar --sparse --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - undel-f2fs-*.img undel-f2fs-*.manifest \
    | xz -9e > "$DEST/undelete-f2fs.tar.xz"
(cd "$DEST" && sha256sum undelete-f2fs.tar.xz > MANIFEST.sha256)
ls -l "$DEST"
