# Runs in a Linux >= 6.13 VM with CONFIG_XFS_RT (Ubuntu mainline 6.19) and
# xfsprogs >= 6.14: XFS volumes with realtime GROUPS (metadir), files written by
# the kernel. Output: xfs-rtg-<n>.data|.rt|.sha|.info in $OUT, else
# ${RAWFS_FIXTURES_OUT:-target/images}.
#   a: metadir + reflink + rmapbt (reflinked copies in realtime groups)
#   b: metadir only (no reflink, no rmapbt)
#   c: like a, plus a file that shares 60 separate ranges of another (many
#      reference-count records: the tree gets levels)
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"
set -ex
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/make_test_images_common.sh"
. "$HERE/par.sh"
export PATH=${XFSPROGS:-$RAWFS_WORK/xfsb/inst/sbin}:$PATH
# (the VM does not pass the environment: set OUT in the job script to change it)
recipe_out "${OUT:-}"
W=/mnt/rtgw; mkdir -p $W; mount -t tmpfs -o size=1200M tmpfs $W
# compressible but position-dependent content (keeps the packed fixture small)
# w PATH SEED SIZE [PATH SEED SIZE ...]: the files, in this order
w() { python3 -c "
import random,sys,struct
a=sys.argv[1:]
for p,s,n in zip(a[0::3],a[1::3],a[2::3]):
    r=random.Random(int(s)); n=int(n); unit=r.randbytes(200)
    out=bytearray()
    i=0
    while len(out)<n:
        out+=struct.pack('<Q',i)+unit; i+=1
    with open(p,'wb') as f: f.write(bytes(out[:n]))" "$@"; }
build() {  # name mkfs-options
  local n=$1 top=$W M=/mnt/rtgm-$1 LD LR k f files=(); shift
  local W=$top/$n   # this image's own folder and mount point
  mkdir -p $W $M; truncate -s 300M $W/d.img; truncate -s 85M $W/r.img
  LD=$(losetup -f --show $W/d.img); LR=$(losetup -f --show $W/r.img)
  mkfs.xfs -q -f "$@" -r rtdev=$LR,rgsize=16m $LD || exit 1
  mount -o rtdev=$LR $LD $M || exit 1
  mkdir $M/rt $M/plain; xfs_io -c "chattr +t" $M/rt
  w $M/rt/big1.bin 1 6000000; w $M/rt/big2.bin 2 6000000; w $M/rt/big3.bin 3 6000000
  w $M/rt/mid.bin 4 300000; w $M/rt/tiny.bin 5 100; w $M/plain/data.bin 6 200000
  for k in $(seq 1 40); do files+=($M/rt/f$k.bin $((10+k)) $((k*9000+1))); done; w "${files[@]}"
  for k in 3 8 13 21 30; do rm $M/rt/f$k.bin; done
  w $M/rt/late.bin 99 700000
  mkdir $M/rt/sub; w $M/rt/sub/in.bin 7 90000; mkdir $M/plain/p; w $M/plain/p/x.bin 8 5000
  ln -s big1.bin $M/rt/link; echo hello > $M/plain/hello.txt
  if [ $n = a ]; then
    cp --reflink=always $M/rt/mid.bin $M/rt/mid-clone.bin
    cp --reflink=always $M/rt/big2.bin $M/rt/big2-clone.bin
    w $M/rt/mid.bin 77 300000      # rewrite of a shared file
  fi
  if [ $n = c ]; then
    cp --reflink=always $M/rt/mid.bin $M/rt/mid-clone.bin
    cp --reflink=always $M/rt/big2.bin $M/rt/big2-clone.bin
    w $M/rt/mid.bin 77 300000
    w $M/rt/part-src.bin 55 9000000
    : > $M/rt/part-clone.bin
    for k in $(seq 0 59); do
      xfs_io -c "reflink $M/rt/part-src.bin $((k*131072)) $((k*131072)) 65536" $M/rt/part-clone.bin
    done
  fi
  sync -f $M; (cd $M && find . -type f | sort | xargs sha256sum) > $W/sha
  xfs_info $M > $W/info
  umount $M; xfs_repair -n -r $LR $LD > $W/repair 2>&1 && echo REPAIR-OK
  tail -3 $W/repair
  losetup -d $LD $LR
  for f in d.img r.img; do cp --sparse=always $W/$f $OUT/xfs-rtg-$n.$([ $f = d.img ] && echo data || echo rt); done
  cp $W/sha $OUT/xfs-rtg-$n.sha; cp $W/info $OUT/xfs-rtg-$n.info
  rm -rf "${W:?}"
}
par build a -m metadir=1,reflink=1,rmapbt=1
par build b -m metadir=1,reflink=0,rmapbt=0
par build c -m metadir=1,reflink=1,rmapbt=1
par_wait
umount $W
chmod a+r $OUT/xfs-rtg-*
echo RTG-FIXTURE-DONE
