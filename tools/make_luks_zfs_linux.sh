# Runs in the Linux VM: a ZFS mirror of two plain image files, written by the
# kernel (the VM's kernel crypto cannot unlock LUKS keyslots, so the LUKS
# layer is added on the host by tools/luks_wrap.sh). Output, in $OUT:
#   luks-zfs-plain-{0,1}.img  luks-zfs.manifest
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"   # VM jobs are started with sh
set -x
HERE="$(cd "$(dirname "$0")" && pwd -P)"; ROOT="$(dirname "$HERE")"
# New images never go to fixtures/ (the stored ones): see RAWFS_FIXTURES_OUT.
NEW=$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")
OUT=$(realpath -m "${OUT:-$NEW/luks}")
case "$OUT/" in "$ROOT/fixtures/"*) echo "refusing to write under fixtures/: $OUT" >&2; exit 1;; esac
mkdir -p "$OUT"
MAN=$ROOT/tools/base/zfs_manifest.py
zpool destroy -f lzp 2>/dev/null; zpool export -f lzp 2>/dev/null
P=/tmp/lz; rm -rf $P; mkdir -p $P/m
w() { python3 -c "import random,sys;open(sys.argv[1],'wb').write(random.Random(int(sys.argv[2])).randbytes(int(sys.argv[3])))" "$@"; }
# Loop devices (the pool starts at byte 0).
W=/tmp/lzp; mkdir -p $W   # a tmpfs (/var/tmp is the host's 9p share); copied out after the export
mountpoint -q $W || mount -t tmpfs -o size=512m tmpfs $W
for i in 0 1; do rm -f $W/luks-zfs-plain-$i.img; truncate -s 100M $W/luks-zfs-plain-$i.img; done
L=""
for i in 0 1; do L="$L $(losetup -f --show $W/luks-zfs-plain-$i.img)"; done
set -- $L
zpool create -f -o ashift=12 -O mountpoint=$P/m lzp mirror $1 $2
mkdir -p $P/m/d
for i in 1 2 3 4 5 6; do w $P/m/d/f$i.bin $i $((50000 + i*7000)); done
w $P/m/big.bin 99 1200000
echo "hello mirror luks" > $P/m/d/hello.txt
sync
python3 $MAN $P/m $OUT/luks-zfs.manifest
zpool export lzp
for l in $L; do losetup -d $l; done
for i in 0 1; do cp --sparse=always $W/luks-zfs-plain-$i.img $OUT/; done
umount $W
chmod a+r $OUT/luks-zfs-plain-*
ls -la $OUT/luks-zfs-plain-*
echo LZ-DONE
