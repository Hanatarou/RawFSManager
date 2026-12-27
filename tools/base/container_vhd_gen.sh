#!/usr/bin/env bash
# Builds the VHD / VHDX / VDI fixtures (fixtures/container-vhd/*.tar.xz).
# Needs qemu-img, e2fsprogs, python3 and xz; the differencing images are
# written by container_vhd_gen.py (qemu cannot make them) and are checked with
# libvhdi (vhdiinfo, vhdimount) when it is installed.
#
#   a-*   ext4 volume A (12 MiB, a hole, then 4 MiB of junk), plain images made by qemu-img
#   b-*   differencing images holding volume B (zeros after the file system)
#   c-*   differencing images on top of b-* holding volume C
#   special images: a VHD whose footer at the end is gone, a VHDX with a log to replay
#
# Usage: tools/base/container_vhd_gen.sh   (output in $BASE_OUT, default .base-work/container-vhd)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/container-vhd}"
PY="python3 -I $HERE/container_vhd_gen.py"
W="$OUT/work"
D="$OUT/container-vhd"
rm -rf "$W" "$D"
mkdir -p "$W" "$D"
export PYTHONHASHSEED=0

make_volume() { # TAG TAIL
  $PY tree "$W/tree-$1" "$1"
  mke2fs -q -F -t ext4 -b 4096 -L "cvhd-$1" -d "$W/tree-$1" "$W/$1.ext4" 12M
  e2fsck -fn "$W/$1.ext4" >/dev/null
  $PY disk "$W/$1.ext4" "$W/$1.raw" "$1" "$2" > "$D/$1.disk.sha256"
  cp "$W/tree-$1.manifest" "$D/$1.manifest"
}
make_volume a junk
make_volume b zero
make_volume c junk

# Plain images of volume A (qemu-img).
qemu-img convert -f raw -O vpc -o subformat=dynamic "$W/a.raw" "$D/a-vhd-dynamic.vhd"
qemu-img convert -f raw -O vpc -o subformat=fixed "$W/a.raw" "$D/a-vhd-fixed.vhd"
qemu-img convert -f raw -O vhdx -o subformat=dynamic,block_size=2097152 "$W/a.raw" "$D/a-vhdx-dynamic.vhdx"
qemu-img convert -f raw -O vhdx -o subformat=fixed,block_size=2097152 "$W/a.raw" "$D/a-vhdx-fixed.vhdx"
qemu-img convert -f raw -O vdi "$W/a.raw" "$D/a-vdi-dynamic.vdi"
qemu-img convert -f raw -O vdi -o static=on "$W/a.raw" "$D/a-vdi-fixed.vdi"
# The same volume in the other formats of the same family: a plain image of B
# (parent of nothing) is not stored; the differencing images need A as parent.

# Differencing images: B over A, C over B.
VHD_TS=0 $PY vhd-diff "$D/b-vhd-diff.vhd" "$D/a-vhd-dynamic.vhd" "$W/a.raw" "$W/b.raw" b-vhd \
  'W2ru=.\a-vhd-dynamic.vhd' 'W2ku=C:\vm\disks\a-vhd-dynamic.vhd'
$PY vhd-diff "$D/b-vhd-diff-macx.vhd" "$D/a-vhd-dynamic.vhd" "$W/a.raw" "$W/b.raw" b-vhd-macx \
  'MacX=file:///Users/test/vm/a-vhd-dynamic.vhd'
$PY vhd-diff "$D/b-vhd-diff-named.vhd" "$D/a-vhd-dynamic.vhd" "$W/a.raw" "$W/b.raw" b-vhd-named
$PY vhd-diff "$D/c-vhd-diff.vhd" "$D/b-vhd-diff.vhd" "$W/b.raw" "$W/c.raw" c-vhd \
  'W2ru=.\b-vhd-diff.vhd'
$PY vhdx-diff "$D/b-vhdx-diff.vhdx" "$D/a-vhdx-dynamic.vhdx" "$W/a.raw" "$W/b.raw" b-vhdx
$PY vhdx-diff "$D/c-vhdx-diff.vhdx" "$D/b-vhdx-diff.vhdx" "$W/b.raw" "$W/c.raw" c-vhdx
$PY vdi-diff "$D/b-vdi-diff.vdi" "$D/a-vdi-dynamic.vdi" "$W/a.raw" "$W/b.raw" b-vdi
$PY vdi-diff "$D/c-vdi-diff.vdi" "$D/b-vdi-diff.vdi" "$W/b.raw" "$W/c.raw" c-vdi

# 4096-byte logical sectors (the disk is 24 MiB, a multiple of 4096): plain and differencing.
$PY disk-4k "$W/a.raw" "$W/a4k.raw" > "$D/a4k.disk.sha256"
$PY disk-4k "$W/b.raw" "$W/b4k.raw" > "$D/b4k.disk.sha256"
$PY vhdx-4k "$D/a-vhdx-4k.vhdx" "$W/a4k.raw" a4k
$PY vhdx-4k "$D/b-vhdx-4k-diff.vhdx" "$W/b4k.raw" b4k "$D/a-vhdx-4k.vhdx" "$W/a4k.raw"

# Special images.
$PY vhd-nofooter "$D/a-vhd-dynamic.vhd" "$D/a-vhd-nofooter.vhd"
VHDX_LOG_RAW="$W/a.raw" $PY vhdx-log "$D/a-vhdx-dynamic.vhdx" "$D/a-vhdx-log.vhdx" log > "$D/a-vhdx-log.disk.sha256"

# Judges ------------------------------------------------------------------------
sum() { sha256sum "$1" | cut -d' ' -f1; }
for img in a-vhd-dynamic.vhd a-vhd-fixed.vhd a-vhdx-dynamic.vhdx a-vhdx-fixed.vhdx a-vdi-dynamic.vdi a-vdi-fixed.vdi; do
  qemu-img convert -O raw "$D/$img" "$W/judge.raw"
  # qemu counts the footer of a fixed VHD as part of the disk: compare the disk only.
  truncate -s 25171968 "$W/judge.raw"
  [ "$(sum "$W/judge.raw")" = "$(cat "$D/a.disk.sha256")" ] || { echo "qemu reads $img differently"; exit 1; }
  case "$img" in *.vhd) ;; *) qemu-img check "$D/$img" >/dev/null ;; esac
done
cp "$D/a-vhdx-log.vhdx" "$W/log.vhdx"
qemu-img check -r all "$W/log.vhdx" >/dev/null
qemu-img convert -O raw "$W/log.vhdx" "$W/judge.raw"
[ "$(sum "$W/judge.raw")" = "$(cat "$D/a-vhdx-log.disk.sha256")" ] || { echo "qemu replays the log differently"; exit 1; }
qemu-img convert -O raw "$D/a-vhd-nofooter.vhd" "$W/judge.raw"
[ "$(sum "$W/judge.raw")" = "$(cat "$D/a.disk.sha256")" ] || { echo "qemu reads the VHD without footer differently"; exit 1; }
rm -f "$W/judge.raw"
if command -v vhdimount >/dev/null; then
  # qemu-img does not open VHDX with 4096-byte sectors: libvhdi judges the plain one.
  mkdir -p "$W/mnt"
  vhdimount "$D/a-vhdx-4k.vhdx" "$W/mnt" >/dev/null 2>&1
  [ "$(sum "$W/mnt/vhdi1")" = "$(cat "$D/a4k.disk.sha256")" ] || { fusermount -u "$W/mnt"; echo "libvhdi reads the 4K VHDX differently"; exit 1; }
  fusermount -u "$W/mnt"
  # libvhdi has no flattened view of a chain: every layer is a file of its own and
  # each sector of the disk has to be in one of them.
  mkdir -p "$W/mnt"
  for pair in b-vhd-diff.vhd:b b-vhd-diff-macx.vhd:b b-vhd-diff-named.vhd:b c-vhd-diff.vhd:c b-vhdx-diff.vhdx:b c-vhdx-diff.vhdx:c b-vhdx-4k-diff.vhdx:b4k; do
    img="${pair%%:*}"; v="${pair##*:}"
    vhdimount "$D/$img" "$W/mnt" >/dev/null 2>&1
    $PY layers-judge "$W/mnt" "$W/$v.raw" || { fusermount -u "$W/mnt"; echo "libvhdi disagrees on $img"; exit 1; }
    fusermount -u "$W/mnt"
  done
fi
(cd "$D" && ls)
echo "pack with: tools/pack_fixture.sh $OUT container-vhd container-vhd.tar.xz container-vhd/<files>"
