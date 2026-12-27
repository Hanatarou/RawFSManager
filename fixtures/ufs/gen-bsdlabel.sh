#!/usr/bin/env bash
# Builds the two disk images with a BSD label (UFS in label partitions) inside
# the FreeBSD VM, with gpart and newfs:
#   ufs-bsdlabel-whole  BSD label on the whole disk: a (UFS), b (swap), d (UFS)
#   ufs-mbr-bsdlabel    MBR with one FreeBSD slice (0xA5) holding that label
# and, for each UFS partition, <image>.<letter>.manifest: one line per file
#   ./path sha256 size
# Usage: fixtures/ufs/gen-bsdlabel.sh   (needs tools/fbsd_job.sh)
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
OUT="$FIXOUT/ufs"
JOB=$(mktemp -d /tmp/ufs-bsdlabel.XXXXXX)
mkdir -p "$OUT"

cat > "$JOB/run.sh" <<'EOS'
# fbsd_job.py brings back what is in /job/res
mkdir -p /job/res; cd /job
exec > /job/res/log.txt 2>&1
W=/tmp/w; mkdir -p $W

fill() { # fill DIR TAG: the files of a partition (names and contents differ per partition)
  mkdir -p $1/sub/deeper
  yes "$2 first file line" | nl -ba | head -c 150000 > $1/first.dat
  yes "$2 second file line" | nl -ba | head -c 40000 > $1/sub/second.dat
  yes "$2 third file line" | nl -ba | head -c 700 > $1/sub/deeper/third.txt
  echo "partition $2" > $1/tag.txt
  ln -s tag.txt $1/link
}
manifest() { # manifest DIR OUT
  ( cd $1 && find . -type f | sort | while IFS= read -r p; do
      echo "$p $(sha256 -q "$p") $(stat -f %z "$p")"; done ) > $2
}
populate() { # populate DEV NAME LETTER
  newfs -O2 -U $1 > /dev/null
  M=/mnt/u-$2; mkdir -p $M
  mount $1 $M || return 1
  fill $M "$2-$3"
  manifest $M /job/res/$2.$3.manifest
  umount $M
}

# --- whole disk
whole() {
truncate -s 64m $W/w.img
MD=$(mdconfig -a -t vnode -f $W/w.img)
gpart create -s BSD $MD
gpart add -t freebsd-ufs -s 24m $MD
gpart add -t freebsd-swap -s 8m $MD
gpart add -t freebsd-ufs $MD
gpart show $MD
populate /dev/${MD}a ufs-bsdlabel-whole a
populate /dev/${MD}d ufs-bsdlabel-whole d
fsck_ffs -n /dev/${MD}a > /job/res/ufs-bsdlabel-whole.a.fsck 2>&1
fsck_ffs -n /dev/${MD}d > /job/res/ufs-bsdlabel-whole.d.fsck 2>&1
mdconfig -d -u $MD
gzip -n -9 -c $W/w.img > /job/res/ufs-bsdlabel-whole.img.gz
}

# --- MBR slice
mbr() {
truncate -s 96m $W/m.img
MD=$(mdconfig -a -t vnode -f $W/m.img)
gpart create -s MBR $MD
gpart add -t freebsd -s 64m $MD
gpart create -s BSD ${MD}s1
gpart add -t freebsd-ufs -s 24m ${MD}s1
gpart add -t freebsd-swap -s 8m ${MD}s1
gpart add -t freebsd-ufs ${MD}s1
gpart show $MD ${MD}s1
populate /dev/${MD}s1a ufs-mbr-bsdlabel a
populate /dev/${MD}s1d ufs-mbr-bsdlabel d
mdconfig -d -u $MD
gzip -n -9 -c $W/m.img > /job/res/ufs-mbr-bsdlabel.img.gz
}

# the two disks are independent: side by side
whole & p1=$!
mbr & p2=$!
RC=0
wait $p1 || RC=1
wait $p2 || RC=1
ls -l /job/res
exit $RC
EOS
"$RAWFS_TOOLS/fbsd_job.sh" "$JOB"
cp "$JOB"/res/* "$OUT"/
echo "results in $OUT"
