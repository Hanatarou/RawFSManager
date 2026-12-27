#!/usr/bin/env bash
# Builds the XFS images of the deleted-file tests: the V5 images on this
# machine (root, a kernel that mounts XFS V5 through a loop device, xfsprogs
# for mkfs.xfs and xfs_repair), the V4 images inside the Linux VM (a kernel
# that still mounts V4). Every image is checked with xfs_repair -n.
#
#   ${RAWFS_FIXTURES_OUT:-target/images}/undelete-xfs/undelete-xfs.tar.xz
#                                               the images (sparse) and manifests,
#                                               names relative to fixtures/
#   MANIFEST.sha256, next to it                 SHA-256 of the tarball
#
# Usage: fixtures/undelete-xfs/gen.sh      (run it only to rebuild the base on
# purpose; the tests never generate an image).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-xfs}"
JOB="${LINUX_JOB:-$ROOT/tools/linux_vm_job.sh}"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-xfs"
source "$ROOT/tools/par.sh"
mkdir -p "$OUT" "$DEST"
# the scenarios side by side (each has its own image and mount point), and the VM
v5() { python3 "$HERE/gen_guest.py" "$OUT" "$ROOT" "$1"; }
v4() {
GUEST="$(mktemp /tmp/undel-xfs-guest-XXXXXX.sh)"
cat > "$GUEST" <<EOF
python3 "$HERE/gen_guest.py" "$OUT" "$ROOT" v4 v4_bare 2>&1
EOF
"$JOB" "$GUEST" | tee "$OUT/gen-v4.log"
rm -f "$GUEST"
}
par v4
for s in v5_log v5_bare v5_small v5_over v5_many v5_reflink v5_open; do par v5 "$s"; done
par_wait
cd "$OUT"
tar --sparse --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - undel-xfs-*.img undel-xfs-*.manifest \
    | xz -9e > "$DEST/undelete-xfs.tar.xz"
(cd "$DEST" && sha256sum undelete-xfs.tar.xz > MANIFEST.sha256)
ls -l "$DEST"
