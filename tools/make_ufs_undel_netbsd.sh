#!/usr/bin/env bash
# Makes the NetBSD deleted-file fixtures of undelete-ufs inside the
# NetBSD 10.2 VM (tools/nbsd_job.py): newfs, the NetBSD kernel creates and
# removes the files, NetBSD's own fsck_ffs -n -f judges every image.
#
#   nbw2-<scene>  UFS2 with a WAPBL log (`mount -o log`); the log is 4 MiB for
#   nbw1-<scene>  UFS1 clean/part, the default 1 MiB for fill
#   nbw2-clean2/3 UFS2 with a log: the removal, or the creation, in two commits
#   nb2-clean     UFS2 without a log
#   nb1-clean     UFS1 without a log
# Scenes (as the FreeBSD images of gen.sh): clean (nothing after the removal),
# part (two files of 400 000 bytes written after), fill (files of 1 000 000
# bytes until the volume is full; with the 1 MiB log this wraps the log).
# Every image is 32 MiB; a sync (a WAPBL commit) separates the creation from
# the removal, so the log can keep the metadata as it was before (WAPBL restarts
# the log at its beginning whenever it has drained: what survives of the older
# transactions is what the later ones did not overwrite).
# Manifest `<name>.manifest`: `F|path|size|sha256|ino` kept, `D|...` removed.
# Usage: tools/make_ufs_undel_netbsd.sh [OUTDIR]   (needs nbsd_job.py and a live image)
# OUTDIR: else $RAWFS_FIXTURES_OUT/undelete-ufs (target/images/undelete-ufs);
# never under fixtures/. The two VMs run side by side if the host has 4 cores
# (each takes 2; PAR overrides).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="$(realpath -m "${1:-${RAWFS_FIXTURES_OUT:-$HERE/../target/images}/undelete-ufs}")"
case "$OUT/" in "$(realpath -m "$HERE/../fixtures")/"*) echo "refusing to write under fixtures/: $OUT" >&2; exit 1;; esac
NT="${NBSD_TOOLS:-$HERE}"
export BASE_TOOLS="${BASE_TOOLS:-$HERE/base}"
mkdir -p "$OUT"
SECT=65536     # sectors of one image (32 MiB)
FIRST=2048     # the first partition starts here (room for the disk label)
data() { # data DIR
  mkdir -p "$1"
  python3 -I - "$1" <<'PY'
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
}
job() { # job SPEC...: images "name:newfs-O:log:logsize:scene"
  local JOB; JOB="$(mktemp -d /tmp/undelete-ufs-nb.XXXXXX)"
  data "$JOB/data"
  : > "$JOB/images"
  local k=0 p
  for spec in "$@"; do
    p=$(echo a b e f g h | cut -d' ' -f$((k+1)))
    echo "$spec:$p:$((FIRST + k * SECT))" >> "$JOB/images"
    k=$((k+1))
  done
  cat > "$JOB/run.sh" <<'EOS'
cd /job
mkdir -p /job/res /mnt/u /tmp/w
D=/job/data
# one label for the whole disk: the images start at FIRST sectors, SECT each
{ disklabel wd2 | sed -n '1,/^[0-9]* partitions:/p'
  echo "#        size    offset     fstype [fsize bsize cpg/sgs]"
  echo "  d: $(disklabel wd2 | sed -n 's/^total sectors: //p') 0 unused 0 0"
  k=0; for p in a b e f g h; do
    echo "  $p: $(cat /job/sect) $(( $(cat /job/first) + k * $(cat /job/sect) )) 4.2BSD 1024 8192 0"; k=$((k+1)); done
} > /tmp/label
disklabel -R -r wd2 /tmp/label
disklabel wd2
put() { cp $D/$1 /mnt/u/$2; echo "$2" >> /tmp/w/all; }
for L in $(cat /job/images); do
  f() { echo $L | cut -d: -f$1; }
  N=$(f 1); O=$(f 2); LOG=$(f 3); LOGSZ=$(f 4); SC=$(f 5); P=$(f 6)
  RDEV=/dev/rwd2$P; DEV=/dev/wd2$P
  newfs -O $O $RDEV > /job/res/$N.newfs 2>&1 || { cat /job/res/$N.newfs; exit 1; }
  [ "$LOG" = log ] && [ -n "$LOGSZ" ] && tunefs -l $LOGSZ $RDEV
  if [ "$LOG" = log ]; then MO="-o log"; else MO=""; fi
  mount -t ffs $MO $DEV /mnt/u || { echo MOUNT-FAILED $N; exit 1; }
  rm -f /tmp/w/all
  mkdir -p /mnt/u/keep /mnt/u/gone /mnt/u/many /mnt/u/tree/a/b/c
  put k1 keep/k1
  put small gone/small; put mid gone/mid; put big gone/big; put tail gone/tail; put empty gone/empty
  # clean3: the files are created in two commits
  [ "$SC" = clean3 ] && { sync; sleep 3; }
  for e in $D/e*; do put $(basename $e) many/$(basename $e); done
  put t0 tree/a/t0; put t1 tree/a/b/t1; put t2 tree/a/b/c/t2
  sync; sleep 3; sync; sleep 2
  ( cd /mnt/u; for p in $(cat /tmp/w/all); do
      echo "$p|$(stat -f %z $p)|$(cksum -a sha256 $p | awk '{print $NF}')|$(stat -f %i $p)"; done ) > /tmp/w/rows
  rm /mnt/u/gone/* /mnt/u/many/*
  # clean2: the folder tree is removed in a commit of its own
  [ "$SC" = clean2 ] && { sync; sleep 3; }
  rm -rf /mnt/u/tree
  sync; sleep 3; sync; sleep 2
  case $SC in
    part) mkdir /mnt/u/fill; cp $D/p1 /mnt/u/fill/p1; cp $D/p2 /mnt/u/fill/p2;;
    fill) mkdir /mnt/u/fill; i=0; while cp $D/fillblob /mnt/u/fill/f$i 2>/dev/null; do i=$((i+1)); done;;
  esac
  sync; sleep 3; sync; sleep 2
  ( while IFS='|' read p s h i; do
      case $p in keep/*|fill/*) echo "F|$p|$s|$h|$i";; *) echo "D|$p|$s|$h|$i";; esac
    done < /tmp/w/rows ) > /job/res/$N.manifest
  umount /mnt/u
  dumpfs -s $RDEV 2>&1 | egrep 'format|bsize|fsize|wapbl|flags|ncg|ipg' > /job/res/$N.dumpfs
  fsck_ffs -n -f $RDEV > /job/res/$N.fsck 2>&1; echo "fsck exit $?" >> /job/res/$N.fsck
  echo "@@BEGIN $N.fsck"; cat /job/res/$N.fsck; echo "@@END $N.fsck"
  echo "@@BEGIN $N.manifest"; cat /job/res/$N.manifest; echo "@@END $N.manifest"
  echo "@@BEGIN $N.dumpfs"; cat /job/res/$N.dumpfs; echo "@@END $N.dumpfs"
done
echo ALL-DONE
EOS
  echo $SECT > "$JOB/sect"; echo $FIRST > "$JOB/first"
  python3 -I "$NT/nbsd_job.py" "$JOB" --disk disk=$(( (FIRST + 6 * SECT) / 2048 + 1 )) --timeout 5400
  grep -q ALL-DONE "$JOB/console.log" || { echo "job failed: $JOB"; exit 1; }
  k=0
  for spec in "$@"; do
    N="${spec%%:*}"
    dd if="$JOB/out/disk.img" of="$OUT/$N.img" bs=1M iflag=skip_bytes,count_bytes skip=$(( (FIRST + k * SECT) * 512 )) count=$((SECT * 512)) conv=sparse status=none
    for x in fsck manifest dumpfs; do cp "$JOB/res/$N.$x" "$OUT/$N.$x"; done
    grep -q '^fsck exit 0' "$OUT/$N.fsck" || { echo "fsck of $N failed"; exit 1; }
    k=$((k+1))
  done
  rm -rf "$JOB"
}
# name:newfs -O:log|plain:log bytes:scene
PAR="${PAR:-$(( $(nproc) / 2 ))}"; [ "$PAR" -ge 1 ] || PAR=1
. "$HERE/par.sh"
par job nbw2-clean:2:log:4194304:clean nbw2-part:2:log:4194304:part nbw2-fill:2:log::fill nb2-clean:2:plain::clean nbw2-clean2:2:log:4194304:clean2 nbw2-clean3:2:log:4194304:clean3
par job nbw1-clean:1:log:4194304:clean nbw1-part:1:log:4194304:part nbw1-fill:1:log::fill nb1-clean:1:plain::clean
par_wait
