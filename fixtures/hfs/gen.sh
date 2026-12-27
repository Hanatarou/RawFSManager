#!/usr/bin/env bash
# Rebuilds hfs-images.tar.xz (in target/images/hfs, or $RAWFS_FIXTURES_OUT/hfs; (read tests in tests/all/hfs_classic.rs).
#
# Needs the Linux VM job runner (LINUX_JOB, default $RAWFS_WORK/vm2/vmq.sh)
# with the kernel `hfs` driver and hfsprogs (mkfs.hfs, fsck.hfs). The volumes
# are filled by the Linux kernel driver, so their layout is a real driver's.
# tools/make_hfs_linux.sh writes OUT/hfs-a|b.img, .manifest and .dirs.
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
LINUX_JOB=${LINUX_JOB:-$RAWFS_WORK/vm2/vmq.sh}
ROOT=$(cd "$HERE/../.." && pwd)
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/hfs"
mkdir -p "$DEST"
rm -rf /tmp/hfsout
"$LINUX_JOB" "$HERE/../../tools/make_hfs_linux.sh"
cd /tmp/hfsout
tar -cf - hfs-a.img hfs-a.manifest hfs-a.dirs hfs-b.img hfs-b.manifest hfs-b.dirs | xz > "$DEST/hfs-images.tar.xz"
(cd "$DEST" && sha256sum hfs-images.tar.xz > MANIFEST.sha256)
(cd /tmp/hfsout && sha256sum hfs-a.img hfs-b.img >> "$DEST/MANIFEST.sha256")
