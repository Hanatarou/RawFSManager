# Runs in the Linux VM: pools with more than one top-level vdev, written by
# the kernel with data spread over every vdev:
#   zfs-mv-stripe-{0,1,2}  rfmvs   three plain disks (a stripe)
#   zfs-mv-mm-{0..3}       rfmvm   two mirrors of two disks
#   zfs-mv-mix-{0..3}      rfmvx   a raidz1 of three disks plus a plain disk
#   zfs-mv-slog-{0,1}      rfmvl   one disk plus a separate log device
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"   # VM jobs are started with sh
set -x
HERE="$(cd "$(dirname "$0")" && pwd -P)"; ROOT="$(dirname "$HERE")"
# New images never go to fixtures/ (the stored ones): see RAWFS_FIXTURES_OUT.
NEW=$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")
OUT=$(realpath -m "${OUT:-$NEW}")
case "$OUT/" in "$ROOT/fixtures/"*) echo "refusing to write under fixtures/: $OUT" >&2; exit 1;; esac
mkdir -p "$OUT"
. "$HERE/par.sh"
# The images are built on a tmpfs (the VM root is a 9p share) and copied sparse.
W=$(mktemp -d /tmp/mvw.XXXXXX); mount -t tmpfs -o size=1500m tmpfs $W
P=/tmp/mv; mkdir -p $P
w() { python3 -c "import random,sys;open(sys.argv[1],'wb').write(random.Random(int(sys.argv[2])).randbytes(int(sys.argv[3])))" "$@"; }
mk() { # name pool size n -> images
  local name=$1 size=$2 n=$3; L=""
  for i in $(seq 0 $((n-1))); do rm -f $OUT/zfs-mv-$name-$i.img; truncate -s $size $W/zfs-mv-$name-$i.img; L="$L $(losetup -f --show $W/zfs-mv-$name-$i.img)"; done
  echo $L
}
fill() { # mountpoint
  local m=$1
  mkdir -p $m/d; for i in $(seq 1 12); do w $m/d/f$i.bin $i $((60000 + i*10000)); done
  w $m/big.bin 99 1500000
  zfs snapshot $2@s1
  rm $m/d/f3.bin $m/d/f5.bin; w $m/d/new.bin 77 300000
  for i in $(seq 1 60); do echo "file $i" > $m/d/small$i.txt; done
  sync
}
fin() { zpool export $1; shift; for l in "$@"; do losetup -d $l; done; }
# One job per pool (own name, mount point, images and loop devices).
stripe() { set -e
D=$(mk stripe 160M 3); set -- $D
zpool create -f -o ashift=12 -O mountpoint=$P/s rfmvs $1 $2 $3; fill $P/s rfmvs; zpool list -v rfmvs; fin rfmvs $D
}
mm() { set -e   # two mirrors
D=$(mk mm 128M 4); set -- $D
zpool create -f -O mountpoint=$P/m rfmvm mirror $1 $2 mirror $3 $4; fill $P/m rfmvm; zpool list -v rfmvm; fin rfmvm $D
}
mix() { set -e   # raidz1 + plain disk (needs -f)
D=$(mk mix 128M 4); set -- $D
zpool create -f -O mountpoint=$P/x rfmvx raidz1 $1 $2 $3; zpool add -f rfmvx $4; fill $P/x rfmvx; zpool list -v rfmvx; fin rfmvx $D
}
slog() { set -e   # disk + log
D=$(mk slog 160M 3); set -- $D
zpool create -f -O mountpoint=$P/l rfmvl $1 $2 log $3; fill $P/l rfmvl; zpool list -v rfmvl; fin rfmvl $D
}
for j in stripe mm mix slog; do par $j; done
par_wait || { echo MV-FIXTURES-FAILED; exit 1; }
cp --sparse=always $W/zfs-mv-*.img $OUT/ || exit 1
umount $W; rmdir $W
chmod a+r $OUT/zfs-mv-*
ls -la $OUT/zfs-mv-*
echo MV-FIXTURES-DONE
