#!/bin/bash
# Run in the Linux VM:  $RAWFS_WORK/vm2/vmq.sh tools/make_crypt_fixtures_linux.sh
# Makes the fscrypt fixtures (ext4 and F2FS) in target/images/crypt with the kernel's own fscrypt.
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
W=$(mktemp -d /tmp/cfx.XXXXXX); mount -t tmpfs -o size=1g tmpfs $W
mk() { # name fstype size mkfs-args...
  local n=$1 t=$2 s=$3; shift 3
  rm -f $O/$n.img; truncate -s ${s}M $W/$n.img
  if [ $t = ext4 ]; then mkfs.ext4 -q -F "$@" $W/$n.img; else mkfs.f2fs -q -f "$@" $W/$n.img; fi || return 1
  python3 $T/make_crypt_fixture.py $t $W/$n.img $O $n || return 1
  cp --sparse=always $W/$n.img $O/
}
modprobe f2fs 2>/dev/null
WANT="${*:-all}"
mk_() { if [ "$WANT" = all ] || [[ " $WANT " == *" $1 "* ]]; then par mk "$@"; fi; }
mk_ ext4-crypt ext4 64 -O encrypt -b 4096
mk_ ext4-crypt-1k ext4 32 -O encrypt -b 1024
mk_ ext4-crypt-ino ext4 64 -O encrypt,stable_inodes -b 4096
mk_ f2fs-crypt f2fs 128 -O encrypt
mk_ f2fs-crypt-ino f2fs 128 -O encrypt
par_wait; rc=$?
umount $W; rmdir $W
ls -la $O
exit $rc
