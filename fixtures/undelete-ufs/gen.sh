#!/usr/bin/env bash
# Builds the UFS deleted-file fixtures: inside the FreeBSD 15.1 VM (newfs, the
# native kernel deletes the files, fsck_ffs -n judges every image) and inside
# the NetBSD 10.2 VM (tools/make_ufs_undel_netbsd.sh, fsck_ffs -n -f judges).
# Needs tools/fbsd_job.sh, tools/nbsd_job.py (qemu) and python3.
# Output: ufs-undelete-images.tar.xz and MANIFEST.sha256 in
# ${RAWFS_FIXTURES_OUT:-target/images}/undelete-ufs/.
# REPACK=dir packs the images already in `dir` (no VM runs): the tar and xz
# steps are deterministic, so the same images give the same tarball.
#
# FreeBSD variants (newfs flags):  u2 (-O2), u2su (-O2 -U), u2j (-O2 -j: soft
# updates journal), u1su (-O1 -U), u1 (-O1), u1j (-O1 -j, when newfs accepts
# it), u2gj / u1gj (-O2 / -O1 -J on a gjournal provider of 160 MiB with a
# 128 MiB journal, the smallest gjournal accepts; the image is the whole provider).  Scenarios (suffix):
#   clean   files, a folder tree and 40 small files deleted, nothing written after
#   part    the same, then two more files written
#   fill    the same, then the free space filled with other files
# Manifest `<name>.manifest`: `F|path|size|sha256|ino` kept, `D|path|size|sha256|ino` deleted.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-ufs}"
export BASE_TOOLS="${BASE_TOOLS:-$ROOT/tools/base}"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-ufs"; mkdir -p "$DEST"
source "$ROOT/tools/par.sh"
# xz stays -9e -T1 here: REPACK has to give the stored tarball byte for byte
pack() { # pack DIR: the tarball and the manifest from the files of DIR
  cd "$1"
  tar --sort=name --mtime='2026-01-01 00:00Z' --owner=0 --group=0 --numeric-owner --transform 's,^,undelete-ufs/,' \
      -cf - *.img *.manifest *.fsck *.dumpfs 2>/dev/null | xz -9e -T1 > "$DEST/ufs-undelete-images.tar.xz"
  {
    for f in *.img *.manifest; do sha256sum "$f"; done
    (cd "$DEST" && sha256sum ufs-undelete-images.tar.xz)
  } > "$DEST/MANIFEST.sha256"
}
if [ -n "${REPACK:-}" ]; then pack "$(realpath "$REPACK")"; exit 0; fi
rm -rf "$OUT"; mkdir -p "$OUT"
# FreeBSD (below) and NetBSD (tools/make_ufs_undel_netbsd.sh) are separate VMs
freebsd() {
JOB="$(mktemp -d /tmp/undelete-ufs.XXXXXX)"
mkdir -p "$JOB/data"
python3 -I - "$JOB/data" <<'PY'
import os, sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob
d = sys.argv[1]
files = {"small": 3000, "mid": 70000, "big": 1500000, "k1": 20000, "tail": 5000,
         "t0": 5000, "t1": 9000, "t2": 200000, "fillblob": 1000000, "p1": 400000, "p2": 400000,
         "empty": 0}
for i in range(40):
    files["e%03d" % i] = 300 + 37 * i
for n, s in files.items():
    open(os.path.join(d, n), "wb").write(blob(n, s))
PY
cat > "$JOB/run.sh" <<'EOS'
cd /job
mkdir -p /job/res /mnt/u /tmp/w
exec > /job/res/log.txt 2>&1
D=/job/data
put() { # put DATA DEST  (records the file in the manifest list)
  cp $D/$1 /mnt/u/$2; echo "$2" >> /tmp/w/all
}
scene() { # scene NAME SCENE: fill the mounted volume, remove, write the manifest
  N=$1; sc=$2
  rm -f /tmp/w/all
  mkdir -p /mnt/u/keep /mnt/u/gone /mnt/u/many /mnt/u/tree/a/b/c
  put k1 keep/k1
  put small gone/small; put mid gone/mid; put big gone/big; put tail gone/tail; put empty gone/empty
  for e in $D/e*; do put $(basename $e) many/$(basename $e); done
  put t0 tree/a/t0; put t1 tree/a/b/t1; put t2 tree/a/b/c/t2
  sync; sleep 5
  ( cd /mnt/u; for p in $(cat /tmp/w/all); do
      echo "$p|$(stat -f %z $p)|$(sha256 -q $p)|$(stat -f %i $p)"; done ) > /tmp/w/rows
  rm /mnt/u/gone/* /mnt/u/many/*; rm -rf /mnt/u/tree
  sync; sleep 3
  case $sc in
    part) mkdir /mnt/u/fill; cp $D/p1 /mnt/u/fill/p1; cp $D/p2 /mnt/u/fill/p2;;
    fill) mkdir /mnt/u/fill; i=0; while cp $D/fillblob /mnt/u/fill/f$i 2>/dev/null; do i=$((i+1)); done;;
  esac
  sync; sleep 2
  ( while IFS='|' read p s h i; do
      case $p in keep/*|fill/*) echo "F|$p|$s|$h|$i";; *) echo "D|$p|$s|$h|$i";; esac
    done < /tmp/w/rows ) > /job/res/$N-$sc.manifest
}
mk() { # mk NAME NEWFS-ARGS...
  N=$1; shift
  for sc in clean part fill; do
    I=/tmp/w/$N-$sc.img
    truncate -s 32m $I
    MD=$(mdconfig -a -t vnode -f $I)
    if ! newfs "$@" /dev/$MD > /dev/null 2>&1; then
      echo "newfs $* refused"; mdconfig -d -u $MD; rm -f $I; return
    fi
    mount /dev/$MD /mnt/u || { echo "mount failed"; exit 1; }
    scene $N $sc
    umount /mnt/u
    fsck_ffs -n /dev/$MD > /job/res/$N-$sc.fsck 2>&1; echo "fsck exit $?" >> /job/res/$N-$sc.fsck
    mdconfig -d -u $MD
    mv $I /job/res/$N-$sc.img
  done
}
mkgj() { # mkgj NAME UFS-VERSION: UFS on a gjournal provider (128 MiB journal inside 160 MiB)
  N=$1
  kldload geom_journal 2>&1
  for sc in clean part fill; do
    I=/tmp/w/$N-$sc.img
    truncate -s 160m $I
    MD=$(mdconfig -a -t vnode -f $I)
    gjournal label -s 134217728 /dev/$MD || { echo "gjournal label failed"; exit 1; }
    w=0; while [ ! -e /dev/$MD.journal ] && [ $w -lt 30 ]; do sleep 1; w=$((w+1)); done
    newfs -O$2 -J /dev/$MD.journal > /dev/null 2>&1 || { echo "newfs -J failed"; exit 1; }
    sleep 2
    mount -o async /dev/$MD.journal /mnt/u || { echo "gjournal mount failed"; exit 1; }
    scene $N $sc
    umount /mnt/u
    gjournal sync /dev/$MD 2>&1; sleep 3
    fsck_ffs -n /dev/$MD.journal > /job/res/$N-$sc.fsck 2>&1; echo "fsck exit $?" >> /job/res/$N-$sc.fsck
    gjournal stop $MD 2>&1
    mdconfig -d -u $MD -o force   # the stopped journal is tasted again and keeps the device busy
    mv $I /job/res/$N-$sc.img
  done
}
mk u2 -O2
mk u2su -O2 -U
mk u2j -O2 -j
mk u1su -O1 -U
mk u1 -O1
mk u1j -O1 -j
mkgj u2gj 2
mkgj u1gj 1
ls -l /job/res
EOS
FBSD_OUT_MB=2500 "$ROOT/tools/fbsd_job.sh" "$JOB"
cp --sparse=always "$JOB"/res/* "$OUT"/
rm -f "$OUT/log.txt"
for n in u2 u2su u2j u1su u1 u2gj u1gj; do
  for sc in clean part fill; do [ -f "$OUT/$n-$sc.img" ] || { echo "missing $n-$sc.img"; exit 1; }; done
done
for f in "$OUT"/*.fsck; do grep -q "fsck exit 0" "$f" || { echo "fsck_ffs refused $f"; exit 1; }; done
rm -rf "$JOB"
}
PAR=1; [ "$(nproc)" -lt 6 ] || PAR=2   # each VM takes 2 cores
par freebsd
par "$ROOT/tools/make_ufs_undel_netbsd.sh" "$OUT"
par_wait
pack "$OUT"
