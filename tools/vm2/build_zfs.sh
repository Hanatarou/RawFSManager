#!/bin/bash
# Builds OpenZFS for the judge VM (module) and for this system (zfs, zpool,
# zdb, installed under /usr/local). Root. Needs gcc-14 and the headers that
# setup.sh unpacked.
#
#   tools/vm2/build_zfs.sh VMDIR
set -euo pipefail
D="$(realpath -m "${1:?the VM folder}")"
KV=6.19.14-061914-generic
TAG=zfs-2.4.5
COMMIT=443d76f01410fe4e9365039b6950292a6a1d6119
H="$D/x/usr/src/linux-headers-$KV"
M="$D/x/usr/lib/modules/$KV"
[ -d "$H" ] || { echo "no kernel headers in $D (setup.sh with gcc-14)" >&2; exit 1; }
[ -f "$M/extra/zfs.ko" ] && [ -x /usr/local/sbin/zdb ] && exit 0
apt-get install -y -q --no-install-recommends build-essential autoconf automake libtool gawk \
  libssl-dev uuid-dev libblkid-dev zlib1g-dev libaio-dev libattr1-dev libelf-dev libdw1 libtirpc-dev libudev-dev python3 >/dev/null
# The kernel was built by gcc 15; its headers mark some arrays with an
# attribute gcc 14 does not take there, and the ZFS checks use -Werror. The
# mark does not change the code.
sed -i '/CONFIG_CC_HAS_COUNTED_BY/d' "$H/include/generated/autoconf.h" "$H/include/config/auto.conf"
S="$D/zfs-src"; rm -rf "$S"
git clone -q --depth 1 --branch "$TAG" https://github.com/openzfs/zfs "$S"
[ "$(git -C "$S" rev-parse HEAD)" = "$COMMIT" ] || { echo "unexpected commit for $TAG" >&2; exit 1; }
cd "$S"
./autogen.sh >/dev/null
./configure -q --prefix=/usr/local --disable-pyzfs --disable-pam \
  --with-linux="$H" --with-linux-obj="$H" KERNEL_CC=gcc-14
make -s -j"$(nproc)"
make -s -C "$S" install DESTDIR= INSTALL_MOD_PATH="$D/zfs-mod" >/dev/null
ldconfig
mkdir -p "$M/extra"
find "$S/module" -maxdepth 1 -name '*.ko' -exec cp {} "$M/extra/" \;
[ -f "$M/extra/zfs.ko" ] || { echo "zfs.ko was not built" >&2; exit 1; }
depmod -b "$D/x/usr" "$KV"
rm -f "$D/.depmod-done"
cd "$D" && rm -rf "$S" "$D/zfs-mod"
