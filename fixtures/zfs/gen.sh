#!/usr/bin/env bash
# Builds the ZFS fixture images with the native tools: OpenZFS in the Linux
# VM (`zpool create`, kernel writes) and FreeBSD (`makefs -t zfs` and
# `zpool create`). Output goes to ${RAWFS_FIXTURES_OUT:-target/images}/zfs/:
# zfs-*.img plus a manifest of what the kernel sees (zfs-*.manifest) that the
# read tests compare with.
#
#   zfs-basic.img        rfbasic: every ZPL layout (SA, fat/micro ZAP, holes,
#                        embedded, gang, spill, links, xattrs), child datasets,
#                        a snapshot, xattr=dir, encrypted and dedup datasets
#   zfs-comp.img         rfcomp: one dataset per compression and checksum
#   zfs-mirror-{0,1}     rfmirror (2-way mirror)
#   zfs-raidz1-{0..2}    rfraidz1 (ashift 9), zfs-raidz2-{0..3}, zfs-raidz3-{0..4}
#   zfs-legacy.img       rflegacy: pool version 28, ZPL version 4 (znode bonus)
#   zfs-w-*.img          write targets (default features, no features,
#                        snapshot, mirror) with a few kernel-written files
#   zfs-fbsd-*.img       FreeBSD: makefs -t zfs and zpool create
#
# Usage: tools/make_test_images_zfs.sh [linux|fbsd|all]   (default all)
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
OUT="$FIXOUT/zfs"
source "$ROOT/tools/par.sh"
TOOLS="${BASE_TOOLS:-$ROOT/tools/base}"
WHAT="${1:-linux}"
mkdir -p "$OUT"
WORK="$OUT/.zfs-work"
rm -rf "$WORK"; mkdir -p "$WORK"

# ---- content generator and manifest (run in the guests) ----------------------
cp "$ROOT/tools/base/zfs_fill.py" "$WORK/fill.py"

sed -i "s#@TOOLS@#$TOOLS#" "$WORK/fill.py"

cp "$ROOT/tools/base/zfs_manifest.py" "$WORK/manifest.py"

# ---- Linux (OpenZFS kernel module) -------------------------------------------
cat > "$WORK/linux.sh" <<EOF
set -x
OUT=$OUT
W=$WORK
TOOLS=$TOOLS
EOF
cat >> "$WORK/linux.sh" <<'EOF'
cd $W
zfs version
mk() { rm -f $OUT/$1; truncate -s $2 $OUT/$1; losetup -f --show $OUT/$1; }
man() { python3 $W/manifest.py "$1" "$OUT/$2.manifest"; }
P=/tmp/m; mkdir -p $P

# mirror / raidz ------------------------------------------------------------
lay() { # name count ashift vdevtype
  local devs=""
  for i in $(seq 0 $(($2-1))); do devs="$devs $(mk zfs-$1-$i.img 96M)"; done
  zpool create -f -o ashift=$3 -O mountpoint=$P/$1 rf$1 $4 $devs
  python3 $W/fill.py $P/$1 small
  python3 -c "import sys;sys.path.insert(0,'$TOOLS');from data import blob;open('$P/$1/r5m.bin','wb').write(blob('zfs-r5m',5000000))"
  python3 -c "open('$P/$1/odd.bin','wb').write(bytes(range(256))*1001)"
  zfs create -o compression=off -o recordsize=16K rf$1/plain
  python3 -c "import sys;sys.path.insert(0,'$TOOLS');from data import blob;open('$P/$1/plain/p.bin','wb').write(blob('zfs-plain',1234567))"
  man $P/$1 $1; man $P/$1/plain $1-plain
  zpool status rf$1
  zpool export rf$1
  for d in $devs; do losetup -d $d; done
}
# write target ---------------------------------------------------------------
ws() {
L=$(mk zfs-w-snap.img 128M)
zpool create -f -O mountpoint=$P/ws rfws $L
python3 -c "import sys;sys.path.insert(0,'$TOOLS');from data import blob;open('$P/ws/old.bin','wb').write(blob('zfs-old',1000000))"
echo kept > $P/ws/kept.txt
zfs snapshot rfws@s1
echo after > $P/ws/after.txt
zpool export rfws; losetup -d $L
}

# The two small pools side by side (own images, mount points and pool names).
# rfbasic goes after them, alone: it changes a module-wide setting (ganging).
( set -e; lay raidz1 3 9 raidz1 ) & p1=$!
( set -e; ws ) & p2=$!
rc=0
wait $p1 || rc=1
wait $p2 || rc=1
[ $rc = 0 ] || exit 1

# rfbasic -----------------------------------------------------------------
L=$(mk zfs-basic.img 320M)
zpool create -f -o ashift=12 -O compression=lz4 -O xattr=sa -O mountpoint=$P/basic rfbasic $L
python3 $W/fill.py $P/basic full
zfs snapshot rfbasic@snap1
rm $P/basic/noise.bin; echo changed > $P/basic/text.txt; echo new > $P/basic/after-snap.txt
zfs create -o recordsize=4K rfbasic/child
python3 $W/fill.py $P/basic/child small
python3 -c "import random;open('$P/basic/child/rs4k.bin','wb').write(random.Random(8).randbytes(4_500_000))"
zfs create rfbasic/child/grand; echo grand > $P/basic/child/grand/g.txt
zfs create -o mountpoint=$P/elsewhere rfbasic/other; echo other > $P/elsewhere/o.txt
zfs create -o xattr=dir rfbasic/xdir; python3 $W/fill.py $P/basic/xdir small
zfs create -o recordsize=1M rfbasic/big1m
python3 -c "import random;open('$P/basic/big1m/r3m.bin','wb').write(random.Random(9).randbytes(3_000_000))"
zfs create -o recordsize=512 -o compression=off rfbasic/rs512
python3 -c "import sys;sys.path.insert(0,'$TOOLS');from data import blob;open('$P/basic/rs512/r.bin','wb').write(blob('zfs-rs512',300000))"
zfs create -o dnodesize=auto rfbasic/dnauto; python3 $W/fill.py $P/basic/dnauto small
for i in $(seq 1 30); do setfattr -n user.long$i -v $(printf 'v%.0s' $(seq 1 60)) $P/basic/dnauto/tiny.txt; done
zfs create -o compression=off rfbasic/gang
echo 16385 > /sys/module/zfs/parameters/metaslab_force_ganging
[ -e /sys/module/zfs/parameters/metaslab_force_ganging_pct ] && echo 100 > /sys/module/zfs/parameters/metaslab_force_ganging_pct
python3 -c "import sys;sys.path.insert(0,'$TOOLS');from data import blob;open('$P/basic/gang/g.bin','wb').write(blob('zfs-gang',400000))"
sync; zpool sync rfbasic
echo 16777217 > /sys/module/zfs/parameters/metaslab_force_ganging
zfs create -o dedup=on rfbasic/dedup
python3 -c "
import random
import sys;sys.path.insert(0,'$TOOLS');from data import blob
b=blob('zfs-dedup',262144)
for i in range(4): open('$P/basic/dedup/d%d.bin'%i,'wb').write(b)"
echo secretpass | zfs create -o encryption=on -o keyformat=passphrase rfbasic/enc
echo hidden > $P/basic/enc/secret.txt
zfs list -r -t all rfbasic
zpool sync rfbasic
man $P/basic basic
man $P/basic/.zfs/snapshot/snap1 basic-snap1
man $P/basic/child basic-child
man $P/basic/xdir basic-xdir
man $P/basic/dnauto basic-dnauto
man $P/basic/gang basic-gang
man $P/basic/big1m basic-big1m
man $P/basic/rs512 basic-rs512
man $P/basic/dedup basic-dedup
zdb -bbb rfbasic | tail -40
zpool export rfbasic; losetup -d $L

chmod a+r $OUT/zfs-*
echo LINUX-FIXTURES-DONE
EOF

linux_part() {
  "${LINUX_JOB:-$RAWFS_WORK/vm2/vmq.sh}" "$WORK/linux.sh" | tee "$OUT/zfs-linux.log" | tail -5
}

# ---- FreeBSD ----------------------------------------------------------------
fbsd_part() {
  local J="$WORK/fbsd"; mkdir -p "$J"
  cp "$WORK/fill.py" "$WORK/manifest.py" "$J/"
  cat > "$J/run.sh" <<'EOF'
# fbsd_job.py brings back only what is in /job/res
mkdir -p /job/res; cd /job/res
PY=$(command -v python3 || command -v python3.11 || command -v python3.12 || echo none)
echo "python: $PY"; zfs version
# manifest without python: manifest.sh DIR OUT (same columns as manifest.py,
# no extended attributes)
manifest() {
  ( cd "$1" && find . -mindepth 1 ! -path './.zfs*' | sed 's|^\./||' | while IFS= read -r p; do
    hex=$(printf %s "$p" | od -An -tx1 | tr -d ' \n')
    st=$(stat -f '%Lp %u %g %z %l' "$p")
    set -- $st
    if [ -L "$p" ]; then t=l; h=$(readlink "$p" | tr -d '\n' | od -An -tx1 | tr -d ' \n'); sz=$4
    elif [ -d "$p" ]; then t=d; h=-; sz=0
    else t=f; h=$(sha256 -q "$p"); sz=$4; fi
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t-\n' "$hex" $t $1 $2 $3 $sz $5 "$h"
  done | sort > "$2" )
}
mkdir -p /tmp/src
if [ "$PY" != none ]; then $PY /job/fill.py /tmp/src small; else
  echo hello > /tmp/src/tiny.txt; mkdir /tmp/src/d; jot -b line 20000 > /tmp/src/d/lines.txt
  dd if=/dev/random of=/tmp/src/r.bin bs=1k count=700 2>/dev/null; ln -s tiny.txt /tmp/src/l
fi
makefs -t zfs -s 96m -o poolname=rfmk zfs-fbsd-makefs.img /tmp/src
truncate -s 96m zfs-fbsd-zpool.img
MD=$(mdconfig -a -t vnode -f /job/res/zfs-fbsd-zpool.img)
zpool create -f -O mountpoint=/mnt/fz rffz /dev/$MD
cp -a /tmp/src/ /mnt/fz/
if [ "$PY" != none ]; then $PY /job/manifest.py /mnt/fz zfs-fbsd-zpool.manifest; else manifest /mnt/fz /job/res/zfs-fbsd-zpool.manifest; fi
zpool export rffz; mdconfig -d -u $MD
MD=$(mdconfig -a -t vnode -f /job/res/zfs-fbsd-makefs.img)
zpool import -d /dev/$MD -R /mnt rfmk && zpool scrub -w rfmk && zpool status -v rfmk
if [ "$PY" != none ]; then $PY /job/manifest.py /mnt/rfmk zfs-fbsd-makefs.manifest; else manifest /mnt/rfmk /job/res/zfs-fbsd-makefs.manifest; fi
zpool export rfmk; mdconfig -d -u $MD
rm -rf /tmp/src
echo FBSD-FIXTURES-DONE
EOF
  "$RAWFS_TOOLS/fbsd_job.sh" "$J"
  cp --sparse=always "$J"/res/zfs-fbsd-* "$OUT/"
  cp "$J/console.log" "$OUT/zfs-fbsd.log" 2>/dev/null || true
  tail -5 "$OUT/zfs-fbsd.log" || true
}

PAR=2   # two virtual machines at most
if [ "$WHAT" = all ] || [ "$WHAT" = linux ]; then par linux_part; fi
if [ "$WHAT" = all ] || [ "$WHAT" = fbsd ]; then par fbsd_part; fi
par_wait

# ---- feature images (zfs-images-feat.tar.xz) -------------------------------
# dRAID, RAID-Z expansion, device removal, block cloning, dedup (legacy and
# fast_dedup, log flushed and unflushed), sequential rebuild, redacted snapshot.
# Needs OpenZFS 2.3 (userspace + kernel module; built from the zfs-2.3.9 tag
# against the Ubuntu 6.8.0-100 headers, installed under $ZFS_BUILD, spl.ko and
# zfs.ko in $ZFS_BUILD/ko). Runs as root in the Linux VM, which judges every
# pool (zdb -e -bcc, import + scrub, manifest) and aborts on FEAT-FAILED.
#   ZFS_BUILD=$RAWFS_WORK/zfsbuild/inst OUT=fixtures tools/make_zfs_feat_linux.sh
# Packed with:
#   tar -cSf - zfs-draid* zfs-rzx* zfs-rm* zfs-brt* zfs-dd* zfs-fdt* zfs-rb* zfs-rd* | xz -9e > zfs-images-feat.tar.xz

# ---------------------------------------------------------------------------
# zfs-images-resume.tar.xz (zfs-w-resume.img + .props): not made by this script, see
#   tools/make_zfs_resume_linux.sh   (Linux VM with OpenZFS 2.3.x; ZFS_BUILD=<inst dir> OUT=<dir>)
# and pack: tools/pack_fixture.sh <dir> zfs zfs-images-resume.tar.xz zfs-w-resume.img zfs-w-resume.props
