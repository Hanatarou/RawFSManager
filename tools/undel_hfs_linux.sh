#!/bin/sh
# Runs inside the Linux VM (tools: $RAWFS_WORK/vm2/vmq.sh) as root: the HFS+
# volumes for the recover-deleted tests, filled and emptied by the kernel's
# hfsplus driver. Needs DATA (files made by fixtures/undelete-hfsplus/gen.sh)
# and WORK (output: lx-clean.img/.manifest, lx-fill.img/.manifest, lx-ovf and lx-attr;
# default $RAWFS_FIXTURES_OUT/undelete-hfsplus, target/images when unset; never under
# fixtures/). The four volumes are made side by side, each with its own mount point
# (HFS+ does not record it); `sync -f` keeps one volume's flushes off the others.
set -e
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$(realpath -m "${WORK:-${RAWFS_FIXTURES_OUT:-$HERE/../target/images}/undelete-hfsplus}")"
case "$WORK/" in "$(realpath -m "$HERE/../fixtures")/"*) echo "refusing to write under fixtures/: $WORK" >&2; exit 1;; esac
for m in nls_utf8 hfsplus; do modprobe -S "$(uname -r)" $m 2>/dev/null || true; done
mkdir -p "$WORK"
plain() { # plain clean|fill
  sc=$1; m="$WORK/m-$sc"; mkdir -p "$m"
  I="$WORK/lx-$sc.img"; rm -f "$I"; truncate -s 48m "$I"
  mkfs.hfsplus -v undel "$I" > /dev/null
  mount -t hfsplus -o rw "$I" "$m"
  mkdir -p "$m/keep" "$m/gone" "$m/many" "$m/tree/a/b/c"
  cp "$DATA/k1" "$m/keep/k1"
  for f in small mid big tail empty; do cp "$DATA/$f" "$m/gone/$f"; done
  for f in "$DATA"/e*; do cp "$f" "$m/many/$(basename "$f")"; done
  cp "$DATA/t0" "$m/tree/a/t0"; cp "$DATA/t1" "$m/tree/a/b/t1"; cp "$DATA/t2" "$m/tree/a/b/c/t2"
  sync -f "$m"
  : > "$WORK/lx-$sc.manifest"
  for p in keep/k1 gone/small gone/mid gone/big gone/tail gone/empty $(cd "$m" && ls many/*) tree/a/t0 tree/a/b/t1 tree/a/b/c/t2; do
    k=D; case $p in keep/*) k=K;; esac
    printf '%s\t%s\t%s\t%s\n' $k "$p" "$(stat -c %s "$m/$p")" "$(sha256sum < "$m/$p" | cut -d' ' -f1)" >> "$WORK/lx-$sc.manifest"
  done
  rm -f "$m"/gone/* "$m"/many/*; rm -rf "$m/tree"
  sync -f "$m"
  if [ $sc = fill ]; then
    mkdir "$m/fill"; i=0
    while cp "$DATA/fillblob" "$m/fill/f$i" 2> /dev/null; do i=$((i+1)); done
    sync -f "$m"
  fi
  umount "$m"
}

# lx-ovf: files whose extents do not fit the catalog record (more than 8: the extents
# overflow file), a big one and a small one, deleted; one stays. lx-attr: files with
# extended attributes (the driver keeps only small ones inline), deleted; one stays.
# $DATA/fragsrc is the content of the fragmented files, $DATA/spacer the filler.
# A piece is written and synced, then a filler piece, so the next piece cannot follow it.
frag() { # frag FILE PIECES PIECE_BYTES  (the driver extends a file by a clump of 16 blocks)
  i=0
  while [ $i -lt $2 ]; do
    dd if="$DATA/fragsrc" of="$1" bs=$3 skip=$i count=1 oflag=append conv=notrunc 2> /dev/null
    sync -f "$1"
    dd if="$DATA/spacer" of="$(dirname "$1")/sp.$(basename "$1")" bs=4096 skip=$i count=3 oflag=append conv=notrunc 2> /dev/null
    sync -f "$1"
    i=$((i+1))
  done
}
themed() { # themed ovf|attr
  sc=$1; m="$WORK/m-$sc"; mkdir -p "$m"
  I="$WORK/lx-$sc.img"; rm -f "$I"; truncate -s 48m "$I"
  mkfs.hfsplus -v undel "$I" > /dev/null
  mount -t hfsplus -o rw "$I" "$m"
  mkdir -p "$m/keep" "$m/gone"
  cp "$DATA/k1" "$m/keep/k1"
  if [ $sc = ovf ]; then
    frag "$m/keep/frag60" 60 32768
    frag "$m/gone/zb100" 100 32768
    frag "$m/gone/za50" 50 65536
    cp "$DATA/small" "$m/gone/zsmall"
    list="gone/zb100 gone/za50 gone/zsmall keep/frag60 keep/k1"
  else
    mkdir "$m/gone/adir"
    cp "$DATA/small" "$m/gone/zsmall"; cp "$DATA/mid" "$m/gone/zmid"
    cp "$DATA/tail" "$m/gone/adir/tail"
    list="gone/zsmall gone/zmid gone/adir/tail keep/k1"
  fi
  # More files after them: the catalog nodes split and the old node keeps the records that moved.
  mkdir "$m/keep/fill"; i=0
  while [ $i -lt 400 ]; do cp "$DATA/e$(printf %03d $((i % 40)))" "$m/keep/fill/f$i"; i=$((i+1)); done
  sync -f "$m"
  : > "$WORK/lx-$sc.manifest"
  for p in $list; do
    k=D; case $p in keep/*) k=K;; esac
    printf '%s\t%s\t%s\t%s\n' $k "$p" "$(stat -c %s "$m/$p")" "$(sha256sum < "$m/$p" | cut -d' ' -f1)" >> "$WORK/lx-$sc.manifest"
  done
  [ $sc = ovf ] && for p in $list; do filefrag "$m/$p" | sed 's/^.*\///'; done
  # The driver does not clear a record it removes from the end of a node: the files that were
  # made last go first (zsmall, za50, zb100 sort in that order of removal).
  rm -f "$m"/gone/adir/tail; rm -f "$m"/gone/z*
  sync -f "$m"
  umount "$m"
}

pids=
for sc in clean fill; do plain $sc & pids="$pids $!"; done
for sc in ovf attr; do themed $sc & pids="$pids $!"; done
rc=0
for p in $pids; do wait $p || rc=1; done
exit $rc
