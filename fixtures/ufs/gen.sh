#!/usr/bin/env bash
# Builds the UFS1/UFS2 fixtures inside the FreeBSD 15.1 VM (newfs, the native
# kernel and the native tools), so every image is one FreeBSD itself made.
#
# Output in ${RAWFS_FIXTURES_OUT:-target/images}/ufs/:
#   <name>.img.gz    gzip -n of the image
#   <name>.manifest  one line per object, written by FreeBSD:
#       T|path|mode-octal|uid|gid|flags-octal|size|nlink|ino|sha256|link
#     and one line per extended attribute:
#       X|path|namespace|name|hex value
#   <name>.dumpfs    dumpfs header (for reference)
#   <name>.fsck      fsck_ffs -n output after unmount
#
# Usage: tools/make_test_images_ufs.sh   (needs tools/fbsd_job.sh)
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
OUT="$FIXOUT/ufs"
JOB=$(mktemp -d /tmp/ufs-fixtures.XXXXXX)
mkdir -p "$OUT"

cat > "$JOB/run.sh" <<'EOS'
# fbsd_job.py brings back what is in /job/res
mkdir -p /job/res; cd /job
exec > /job/res/log.txt 2>&1
W=/tmp/w; mkdir -p $W

# Images are independent (own file, md unit and mount point): as many at a
# time as the guest has CPUs; a failed one fails the job.
NCPU=$(sysctl -n hw.ncpu); RC=0; PIDS=; RUNNING=0
par_wait() { for p in $PIDS; do wait $p || RC=1; done; PIDS=; RUNNING=0; }
par() { "$@" & PIDS="$PIDS $!"; RUNNING=$((RUNNING+1)); [ $RUNNING -lt $NCPU ] || par_wait; }

gen() { # gen SIZE FILE TAG  -- numbered text lines, different in every block
  yes "$3 ufs fixture line" | nl -ba | head -c $1 > $2
}

populate() { # populate DIR UFS-VERSION
  D=$1
  mkdir -p $D/files $D/sparse $D/links $D/deep/a/b/c/d/e/f/g/h/i/j $D/big $D/attrs $D/flags $D/perm
  for s in 0 1 511 512 513 2047 4095 4096 4097 8191 8192 8193 32767 32768 32769 65536 100000 393216 393217 1048579; do
    gen $s $D/files/f$s "s$s"
  done
  gen 5300007 $D/files/large "large"
  gen 300 $D/deep/a/b/c/d/e/f/g/h/i/j/leaf "leaf"
  # sparse files: a hole at the start, in the middle and past the double
  # indirect range of small blocks
  truncate -s 10000000 $D/sparse/hole
  printf 'middle' | dd of=$D/sparse/hole bs=1 seek=5000000 conv=notrunc 2>/dev/null
  printf 'tail' | dd of=$D/sparse/hole bs=1 seek=9999996 conv=notrunc 2>/dev/null
  truncate -s 3000000000 $D/sparse/far
  printf 'far-start' | dd of=$D/sparse/far bs=1 seek=0 conv=notrunc 2>/dev/null
  printf 'far-mid' | dd of=$D/sparse/far bs=1 seek=70000000 conv=notrunc 2>/dev/null
  printf 'far-end' | dd of=$D/sparse/far bs=1 seek=2999999993 conv=notrunc 2>/dev/null
  truncate -s 123457 $D/sparse/empty
  # links
  ln -s ../files/f100000 $D/links/fast
  ln -s "/$(printf 'long-target-%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16)/end" $D/links/slow
  ln -s "$(printf 'x%.0s' $(jot 59))" $D/links/len59
  ln -s "$(printf 'y%.0s' $(jot 60))" $D/links/len60
  ln -s "$(printf 'z%.0s' $(jot 119))" $D/links/len119
  ln -s "$(printf 'w%.0s' $(jot 120))" $D/links/len120
  ln $D/files/f4097 $D/links/hard1
  ln $D/files/f4097 $D/links/hard2
  mkfifo $D/links/fifo
  # a directory of many blocks (and past the direct blocks for small ones)
  for i in $(jot 1500); do
    : > $D/big/entry-with-a-rather-long-name-number-$i
  done
  for i in $(jot 300 1 600 2); do
    rm $D/big/entry-with-a-rather-long-name-number-$i
  done
  # names
  gen 10 "$D/files/acentuação ção.txt" uni
  gen 10 "$D/files/$(printf 'n%.0s' $(jot 255))" longname
  # owners and modes
  gen 100 $D/perm/owned own; chown 1001:2002 $D/perm/owned
  gen 100 $D/perm/suid suid; chmod 4755 $D/perm/suid
  mkdir $D/perm/sticky; chmod 1777 $D/perm/sticky
  gen 100 $D/perm/none none; chmod 000 $D/perm/none
  # extended attributes (UFS2 keeps them in the inode's extattr area)
  if [ $2 = 2 ]; then
    gen 50 $D/attrs/one a1
    setextattr user greeting "hello world" $D/attrs/one
    setextattr user empty "" $D/attrs/one
    setextattr system sys.value "system data" $D/attrs/one
    gen 50 $D/attrs/big a2
    setextattr user big "$(printf 'B%.0s' $(jot 5000))" $D/attrs/big
    setextattr user more "$(printf 'M%.0s' $(jot 40000))" $D/attrs/big
    mkdir $D/attrs/dir
    setextattr user ondir "dir value" $D/attrs/dir
  fi
  # flags
  gen 10 $D/flags/uchg u1; chflags uchg $D/flags/uchg
  gen 10 $D/flags/uappnd u2; chflags uappnd $D/flags/uappnd
  gen 10 $D/flags/schg u3; chflags schg $D/flags/schg
  gen 10 $D/flags/sappnd u4; chflags sappnd $D/flags/sappnd
  gen 10 $D/flags/nodump u5; chflags nodump $D/flags/nodump
}

manifest() { # manifest MOUNTPOINT OUTFILE   (few forks: the guest is slow)
  ( cd $1
    find . -mindepth 1 -print0 | sort -z | xargs -0 stat -f '%HT|%N|%Op|%u|%g|%Of|%z|%l|%i'
    find . -type f -print0 | sort -z | xargs -0 sha256 -r | sed 's/^\([0-9a-f]*\) \(.*\)$/H|\2|\1/'
    find . -type l | sort | while IFS= read -r p; do echo "L|$p|$(readlink "$p")"; done
    for p in $(find ./attrs -mindepth 1 2>/dev/null); do
      for ns in user system; do
        for n in $(lsextattr -q $ns "$p" 2>/dev/null); do
          echo "X|$p|$ns|$n|$(getextattr -qx $ns $n "$p" | tr -d ' \n')"
        done
      done
    done ) > $2
}

mkimg() { # mkimg NAME MB NEWFS-ARGS...
  N=$1; MB=$2; shift 2
  V=2; case "$*" in *-O1*) V=1;; esac
  truncate -s ${MB}m $W/$N.img
  MD=$(mdconfig -a -t vnode -f $W/$N.img)
  newfs "$@" /dev/$MD > /job/res/$N.newfs 2>&1
  M=/mnt/u-$N; mkdir -p $M
  if ! mount /dev/$MD $M; then
    echo "mount failed for $N"; mdconfig -d -u $MD; rm -f $W/$N.img; return
  fi
  populate $M $V
  manifest $M /job/res/$N.manifest
  umount $M
  fsck_ffs -n /dev/$MD > /job/res/$N.fsck 2>&1; echo "fsck exit $?" >> /job/res/$N.fsck
  dumpfs /dev/$MD | head -60 > /job/res/$N.dumpfs
  mdconfig -d -u $MD
  gzip -n -9 -c $W/$N.img > /job/res/$N.img.gz
  rm -f $W/$N.img
}

par mkimg u2su   96 -O2 -U
par mkimg u2     96 -O2
par mkimg u2j    96 -O2 -j
par mkimg u2b4k  96 -O2 -U -b 4096 -f 512
par mkimg u2b64k 128 -O2 -U -b 65536 -f 8192
par mkimg u2f1   96 -O2 -b 8192 -f 8192
par mkimg u1     96 -O1
par mkimg u1su   96 -O1 -U
par mkimg u1b4k  96 -O1 -b 4096 -f 512
par mkimg u2gj   64 -O2 -J

# Empty volumes for the writer (and a small one to fill).
empty() { # empty NAME MB NEWFS-ARGS...
  N=$1; MB=$2; shift 2
  truncate -s ${MB}m $W/$N.img
  MD=$(mdconfig -a -t vnode -f $W/$N.img)
  newfs "$@" /dev/$MD > /job/res/$N.newfs 2>&1
  dumpfs /dev/$MD | head -60 > /job/res/$N.dumpfs
  mdconfig -d -u $MD
  gzip -n -9 -c $W/$N.img > /job/res/$N.img.gz
  rm -f $W/$N.img
}
par empty e2su   32 -O2 -U
par empty e2     32 -O2
par empty e2b4k  32 -O2 -U -b 4096 -f 512
par empty e2b64k 64 -O2 -b 65536 -f 8192
par empty e1     32 -O1
par empty e1b4k  32 -O1 -U -b 4096 -f 512
par empty e2j    32 -O2 -j
par empty e2tiny 4  -O2 -U -b 4096 -f 512
par empty e1tiny 4  -O1 -b 4096 -f 512

# A volume left mounted (fs_clean = 0) and one with a snapshot.
dirty() {
  truncate -s 32m $W/dirty.img
  MD=$(mdconfig -a -t vnode -f $W/dirty.img)
  newfs -O2 -U /dev/$MD > /dev/null
  mkdir -p /mnt/u-dirty; mount /dev/$MD /mnt/u-dirty || return 1
  echo data > /mnt/u-dirty/inside; sync; sleep 2
  cp $W/dirty.img $W/dirty-copy.img
  umount /mnt/u-dirty; mdconfig -d -u $MD
  gzip -n -9 -c $W/dirty-copy.img > /job/res/dirty.img.gz
}
par dirty

snapshot() {
  truncate -s 32m $W/snap.img
  MD=$(mdconfig -a -t vnode -f $W/snap.img)
  newfs -O2 -U /dev/$MD > /dev/null
  mkdir -p /mnt/u-snap; mount /dev/$MD /mnt/u-snap || return 1
  echo before > /mnt/u-snap/kept
  mksnap_ffs /mnt/u-snap/.snap/s1
  echo after > /mnt/u-snap/later
  umount /mnt/u-snap
  fsck_ffs -n /dev/$MD > /job/res/snap.fsck 2>&1
  mdconfig -d -u $MD
  gzip -n -9 -c $W/snap.img > /job/res/snap.img.gz
}
par snapshot

par_wait

# FreeBSD makefs, native and big endian.
mkdir -p $W/tree
populate $W/tree 1
# makefs sizes the image from apparent size: drop the huge sparse files.
rm -f $W/tree/sparse/far $W/tree/sparse/hole
mk() { # mk VERSION ENDIAN
  makefs -t ffs -B $2 -o version=$1 -s 64m $W/mk$1$2.img $W/tree > /job/res/mk$1$2.newfs 2>&1
  gzip -n -9 -c $W/mk$1$2.img > /job/res/mk$1$2.img.gz
}
for v in 1 2; do
  for e in le be; do par mk $v $e; done
done
par_wait
manifest $W/tree /job/res/mk.manifest
ls -l /job/res
exit $RC
EOS

"$RAWFS_TOOLS/fbsd_job.sh" "$JOB"
cp "$JOB"/res/* "$OUT"/
echo "results in $OUT; console in $JOB/console.log"
tail -5 "$OUT/log.txt" || true

# ---------------------------------------------------------------------------
# NetBSD-made images (ufs-images-netbsd.tar.xz). Not made by this script: see
#   tools/make_ufs_old_netbsd.sh    ufsold   (NetBSD 1.6.2 VM, tools/nbsd162_prep.sh first)
#   tools/make_ufs_wapbl_netbsd.sh  wapbl, wapbl_dirty (NetBSD 10.2 VM, tools/nbsd_prep_live.sh first)
# Each writes <name>.img.gz and sidecars to its output folder; judge them with
#   tools/nbsd_judge.sh <image>     (NetBSD 10.2 VM: fsck_ffs -n, kernel mount, fsck again)
# and pack: tar -cJf ufs-images-netbsd.tar.xz ufs/ufsold.* ufs/wapbl* ufs/ufs42.*
# ufs-images-freebsd.tar.xz holds the loose FreeBSD images (acl-ref, gjc, gjl, nfs4).
# ufs-images-netbsd-small.tar.xz (wapbl_small, wapbl_small_dirty: WAPBL log of 64 KiB): made by
#   tools/make_ufs_wapbl_small_netbsd.sh <outdir>   (NetBSD 10.2 VM, same prerequisites as wapbl)
# judge: tools/nbsd_judge.sh wapbl_small.img wapbl_small_dirty.img  (dirty: step 1 shows the orphan; the
# kernel replay in step 3 must leave fsck clean)
