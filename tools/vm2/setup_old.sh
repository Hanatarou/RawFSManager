#!/bin/bash
# The older Linux VM (5.15) of the recipes the current kernel cannot run:
# classic HFS (its driver fails to create files on 6.19) and ReiserFS (removed
# from the kernel). Also builds the ReiserFS module with
# tools/reiserfs_is_leaf.patch (fixtures/reiserfs/README.md says why).
#
#   bash tools/vm2/setup_old.sh DIR     then DIR/vmq.sh SCRIPT
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
D="$(realpath -m "$1")"
VER=5.15.150
KV=5.15.150-0515150-generic
URL=https://kernel.ubuntu.com/mainline/v$VER/amd64
VM_KERNEL=$VER VM_RELEASE=$KV bash "$HERE/setup.sh" "$D"
# its own pid file, so both VMs can be up
sed -i 's#/tmp/vmserve2\.pid#/tmp/vmserve-old.pid#g; s#/tmp/vmserve2\.log#/tmp/vmserve-old.log#g' "$D/vmq.sh" "$D/vmserve.sh"
grep -E "^[0-9a-f]{64}  linux-headers-$VER-" "$D/dl/CHECKSUMS" > "$D/dl/HEADERS"
while read -r _ name; do
  [ -f "$D/dl/$name" ] || curl -sSfL -o "$D/dl/$name" "$URL/$name"
done < "$D/dl/HEADERS"
(cd "$D/dl" && sha256sum -c --quiet HEADERS)
while read -r _ name; do dpkg-deb -x "$D/dl/$name" "$D/x"; done < "$D/dl/HEADERS"
src="$D/dl/linux-$VER.tar.xz"
[ -f "$src" ] || curl -sSfL -o "$src" "https://cdn.kernel.org/pub/linux/kernel/v5.x/linux-$VER.tar.xz"
echo "ee05592b458e7fcdc515b43605883a10cc2f65f2e2b58d60af8a72b93467e4d4  $src" | sha256sum -c --quiet -
rm -rf "$D/reiserfs-src"; mkdir -p "$D/reiserfs-src"
tar -C "$D/reiserfs-src" -xJf "$src" "linux-$VER/fs/reiserfs"
(cd "$D/reiserfs-src/linux-$VER" && patch -p1 -s < "$HERE/../reiserfs_is_leaf.patch")
# the headers are under usr/src, their links are relative to each other
make -s -C "$D/x/usr/src/linux-headers-$KV" M="$D/reiserfs-src/linux-$VER/fs/reiserfs" CONFIG_REISERFS_FS=m -j"$(nproc)" modules
cp "$D/reiserfs-src/linux-$VER/fs/reiserfs/reiserfs.ko" "$D/reiserfs.ko"
touch "$D/.depmod-done"   # done above by setup.sh; in the guest it is very slow
echo "old VM ready in $D"
