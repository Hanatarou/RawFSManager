#!/bin/bash
# Run in the Linux VM:  $RAWFS_WORK/vm2/vmq.sh tools/make_crypt_cf_linux.sh
# Makes the encrypted+casefolded fixtures (ext4 and F2FS) in target/images/crypt with the kernel's own fscrypt:
# the kernel computes the keyed dirhash (SipHash of the casefolded name) that RawFSManager must reproduce.
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"   # VM jobs are started with sh
set -x
HERE="$(cd "$(dirname "$0")" && pwd -P)"; ROOT="$(dirname "$HERE")"
# New images never go to fixtures/ (the stored ones): see RAWFS_FIXTURES_OUT.
NEW=$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")
O=$(realpath -m "$NEW/crypt")
case "$O/" in "$ROOT/fixtures/"*) echo "refusing to write under fixtures/: $O" >&2; exit 1;; esac
mkdir -p "$O"
T=$HERE
. "$HERE/par.sh"
# The images are built on a tmpfs (the VM root is a 9p share) and copied sparse.
W=$(mktemp -d /tmp/cfc.XXXXXX); mount -t tmpfs -o size=512m tmpfs $W
modprobe f2fs 2>/dev/null
rm -f $O/ext4-crypt-cf.img $O/f2fs-crypt-cf.img
ext4_cf() {
  local I=$W/ext4-crypt-cf.img
  truncate -s 64M $I
  mkfs.ext4 -q -F -b 4096 -O encrypt,casefold -E encoding=utf8 $I || return 1
  python3 $T/make_crypt_cf_fixture.py ext4 $I $O ext4-crypt-cf || return 1
  e2fsck -fn $I; echo "e2fsck rc=$?"
  cp --sparse=always $I $O/
}
f2fs_cf() {
  local I=$W/f2fs-crypt-cf.img
  truncate -s 128M $I
  mkfs.f2fs -q -f -O encrypt,casefold -C utf8 $I || return 1
  python3 $T/make_crypt_cf_fixture.py f2fs $I $O f2fs-crypt-cf || return 1
  fsck.f2fs -f --dry-run $I | tail -5; echo "fsck.f2fs rc=$?"
  cp --sparse=always $I $O/
}
par ext4_cf; par f2fs_cf
par_wait; rc=$?
umount $W; rmdir $W
ls -la $O/*-cf.*
exit $rc
