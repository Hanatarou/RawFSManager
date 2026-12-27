#!/usr/bin/env bash
# Builds the btrfs deleted-file fixtures with the Linux kernel (mount, write,
# snapshot, delete, umount) and checks every image with `btrfs check`.
# Needs root, loop devices, btrfs-progs and python3. Output:
# ${RAWFS_FIXTURES_OUT:-target/images}/undelete-btrfs/. The scenarios run side by
# side, each with its own images, loop devices and mount point; `sync -f` keeps one
# volume's flushes (and so its older roots) independent of the others.
#
#   snap     files and a folder tree deleted while a snapshot still holds them
#   old      the same, no snapshot: only the older roots of the superblock
#   comp     zstd, zlib and lzo files, with and without a snapshot
#   patch    freed extents overwritten on the host (checksums must catch it)
#   over     files deleted, then their space taken by other data
#   nocow    a file without checksums (chattr +C), deleted
#   leaf     files deleted, then more commits than the four backup roots keep
#   xxhash   like `old`, checksum type xxhash
#   sha256   like `old`, checksum type sha256
#   blake2   like `old`, checksum type blake2b
#   raid1    like `snap` on two devices, data and metadata raid1
#
# Every image has `<name>.manifest`: `F|path|size|sha256` for the files the
# test made, `D|path` for the ones it deleted afterwards (a folder is `D|dir/`).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-btrfs}"
export BASE_TOOLS="${BASE_TOOLS:-$ROOT/tools/base}"
SIZE=128M
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-btrfs"
source "$ROOT/tools/par.sh"
rm -rf "$OUT"; mkdir -p "$OUT" "$DEST"
W="$(mktemp -d)"
trap 'rm -rf "$W"' EXIT
LOOPS=()
job_cleanup() {
    mountpoint -q "$M" 2>/dev/null && umount "$M" || true
    for l in "${LOOPS[@]}"; do losetup -d "$l" 2>/dev/null || true; done
}
job_start() { # job_start NAME: this job's mount point and cleanup
    NAME="$1"; M="$W/m-$1"; mkdir -p "$M"
    LOOPS=()
    trap job_cleanup EXIT
}

# put FILE SIZE SEED: deterministic, compressible content
put() {
    mkdir -p "$(dirname "$1")"
    python3 - "$1" "$2" "$3" <<'EOF'
import os, sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob
open(sys.argv[1], "wb").write(blob(sys.argv[3], int(sys.argv[2])))
EOF
}
# append FILE SIZE SEED: the same, added at the end, committed
append() {
    python3 - "$1" "$2" "$3" <<'EOF'
import os, sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob
open(sys.argv[1], "ab").write(blob(sys.argv[3], int(sys.argv[2])))
EOF
    sync "$1"
}
# record NAME FILE...: F lines (paths relative to the mount) of what exists
record() {
    local name="$1"; shift
    for f in "$@"; do
        printf 'F|%s|%s|%s\n' "${f#$M/}" "$(stat -c %s "$f")" "$(sha256sum "$f" | cut -d' ' -f1)" >> "$OUT/$name.manifest"
    done
}
dev() { # dev NAME: a fresh loop device on a sparse image, in $DEV
    truncate -s $SIZE "$OUT/$1.img"
    DEV="$(losetup -f --show "$OUT/$1.img")"; LOOPS+=("$DEV")
}
finish() { # finish NAME LOOP...
    local name="$1"; shift
    umount "$M"
    for l in "$@"; do btrfs check --readonly "$l" > "$OUT/$name.check" 2>&1 || { cat "$OUT/$name.check"; exit 1; }; done
    for l in "$@"; do losetup -d "$l"; done
    LOOPS=()
}

tree_files() { # the files every scenario starts with, under $1
    local m="$1"
    put "$m/docs/report.bin" 300000 report
    put "$m/docs/notes.txt" 600 notes
    : > "$m/docs/empty.txt"
    put "$m/tree/a/one.bin" 50000 one
    put "$m/tree/a/b/two.bin" 70000 two
    put "$m/tree/a/b/c/three.bin" 9000 three
    put "$m/tree/top.bin" 4096 top
    put "$m/keep/stay.bin" 100000 stay
    # several extents: one append and one commit at a time
    mkdir -p "$m/big"; : > "$m/big/multi.bin"
    for i in 1 2 3 4 5 6; do append "$m/big/multi.bin" 1048576 "multi$i"; done
}
tree_list() { # the names recorded and deleted
    local m="$1"
    echo "$m/docs/report.bin $m/docs/notes.txt $m/docs/empty.txt $m/tree/a/one.bin $m/tree/a/b/two.bin $m/tree/a/b/c/three.bin $m/tree/top.bin $m/keep/stay.bin $m/big/multi.bin"
}
tree_delete() {
    local m="$1"
    rm "$m/docs/report.bin" "$m/docs/notes.txt" "$m/docs/empty.txt" "$m/big/multi.bin"
    rm -r "$m/tree"
    { echo "D|docs/report.bin"; echo "D|docs/notes.txt"; echo "D|docs/empty.txt"; echo "D|big/multi.bin"; echo "D|tree/"; } >> "$OUT/$NAME.manifest"
}

scenario() { # scenario NAME MKFS-OPTS MOUNT-OPTS SNAPSHOT(yes|no)
    job_start "$1"; local mk="$2" mo="$3" snap="$4" l
    dev "$NAME"; l=$DEV
    # shellcheck disable=SC2086
    mkfs.btrfs -q -f -L "$NAME" $mk "$l"
    mount -o "$mo" "$l" "$M"
    mkdir -p "$M/big"
    tree_files "$M"
    # shellcheck disable=SC2046
    record "$NAME" $(tree_list "$M")
    sync -f "$M"
    if [ "$snap" = yes ]; then
        mkdir -p "$M/snaps"
        btrfs subvolume snapshot -r "$M" "$M/snaps/s1" > /dev/null
        sync -f "$M"
    fi
    tree_delete "$M"
    sync -f "$M"
    finish "$NAME" "$l"
}

par scenario snap "" "noatime" yes
par scenario old "" "noatime" no
par scenario xxhash "--csum xxhash" "noatime" no
par scenario sha256 "--csum sha256" "noatime" no
par scenario blake2 "--csum blake2" "noatime" no

# compressed: each algorithm; the first set is kept by a snapshot, the second is not
comp() {
job_start comp
dev comp; l=$DEV
mkfs.btrfs -q -f -L comp "$l"
mount -o noatime "$l" "$M"
for alg in zstd zlib lzo; do
    mount -o remount,compress-force=$alg "$M"
    put "$M/c-$alg/kept.bin" 400000 "kept-$alg"
    record comp "$M/c-$alg/kept.bin"
done
sync -f "$M"
mkdir -p "$M/snaps"; btrfs subvolume snapshot -r "$M" "$M/snaps/s1" > /dev/null; sync -f "$M"
for alg in zstd zlib lzo; do
    mount -o remount,compress-force=$alg "$M"
    put "$M/c-$alg/gone.bin" 400000 "gone-$alg"
    put "$M/c-$alg/tiny.txt" 300 "tiny-$alg"
    record comp "$M/c-$alg/gone.bin" "$M/c-$alg/tiny.txt"
done
sync -f "$M"
for alg in zstd zlib lzo; do
    rm "$M/c-$alg/kept.bin" "$M/c-$alg/gone.bin" "$M/c-$alg/tiny.txt"
    echo "D|c-$alg/kept.bin" >> "$OUT/comp.manifest"; echo "D|c-$alg/gone.bin" >> "$OUT/comp.manifest"; echo "D|c-$alg/tiny.txt" >> "$OUT/comp.manifest"
done
sync -f "$M"
finish comp "$l"
}
par comp

# patch: the freed space is overwritten on the host, after the unmount
#   w.bin   left alone (control: free, only the old checksums can vouch for it)
#   v1.bin  its whole extent overwritten
#   v2.bin  the middle 100 KB of its extent overwritten
patched() {
job_start patch
dev patch; l=$DEV
mkfs.btrfs -q -f -L patch -m single -d single "$l"
mount -o noatime "$l" "$M"
put "$M/w.bin" 300000 w
put "$M/v1.bin" 800000 v1
put "$M/v2.bin" 800000 v2
record patch "$M/w.bin" "$M/v1.bin" "$M/v2.bin"
sync -f "$M"
phys() { # phys FILE: the logical address of its first extent
    filefrag -v -b4096 "$1" | awk '/^ *0:/ { gsub(/\./, " "); print $4 * 4096 }'
}
P1="$(phys "$M/v1.bin")"; P2="$(phys "$M/v2.bin")"
rm "$M/w.bin" "$M/v1.bin" "$M/v2.bin"
sync -f "$M"
printf 'D|w.bin\nD|v1.bin\nD|v2.bin\n' >> "$OUT/patch.manifest"
finish patch "$l"
# logical -> device offset, from the chunk tree (one device)
over() { # over LOGICAL BYTES: other data on the host
    btrfs inspect-internal dump-tree -t chunk "$OUT/patch.img" | python3 -c '
import re, sys
logical, n = int(sys.argv[2]), int(sys.argv[3])
text = sys.stdin.read()
for m in re.finditer(r"CHUNK_ITEM (\d+)\).*?length (\d+).*?stripe 0 devid 1 offset (\d+)", text, re.S):
    start, length, off = map(int, m.groups())
    if start <= logical < start + length:
        data = (b"OVERWRITTEN-BY-OTHER-DATA " * (n // 26 + 1))[:n]
        with open(sys.argv[1], "r+b") as f:
            f.seek(off + logical - start)
            f.write(data)
        sys.exit(0)
sys.exit("chunk not found")
' "$OUT/patch.img" "$1" "$2"
}
over "$P1" 800000
over "$((P2 + 350000))" 100000
btrfs check --readonly "$OUT/patch.img" > "$OUT/patch.check" 2>&1
}
par patched

# over: the volume is full, so the kernel has to reuse freed extents
#   w.bin and v1.bin are freed, then f1 (preallocated) takes their place
overwritten() {
job_start over
dev over; l=$DEV
mkfs.btrfs -q -f -L over -m single -d single "$l"
mount -o noatime "$l" "$M"
mkdir "$M/fill"
i=0; while fallocate -l 4194304 "$M/fill/big$i" 2>/dev/null; do i=$((i + 1)); done
rm -f "$M/fill/big$i" "$M/fill/big$((i - 1))"
sync -f "$M"
put "$M/w.bin" 300000 w
put "$M/v1.bin" 800000 v1
put "$M/k.bin" 200000 k
record over "$M/w.bin" "$M/v1.bin" "$M/k.bin"
sync -f "$M"
# what is still free goes to a file, so that only the two victims' extents will be free
n=$(( $(stat -f -c '%a' "$M") * 4096 ))
while [ "$n" -gt 0 ] && ! fallocate -l "$n" "$M/fill/tail" 2>/dev/null; do n=$((n - 65536)); done
sync -f "$M"
rm "$M/w.bin" "$M/v1.bin"
printf 'D|w.bin\nD|v1.bin\n' >> "$OUT/over.manifest"
sync -f "$M"
fallocate -l 1100000 "$M/f1.bin"
sync -f "$M"
finish over "$l"
}
par overwritten

# nocow: a file without checksums (chattr +C): nothing can confirm it
nocow() {
job_start nocow
dev nocow; l=$DEV
mkfs.btrfs -q -f -L nocow "$l"
mount -o noatime "$l" "$M"
mkdir "$M/nc"; chattr +C "$M/nc"
put "$M/nc/plain.bin" 200000 nocow
record nocow "$M/nc/plain.bin"
sync -f "$M"
rm "$M/nc/plain.bin"
echo "D|nc/plain.bin" >> "$OUT/nocow.manifest"
sync -f "$M"
finish nocow "$l"
}
par nocow

# leaf: more commits than the four backup roots keep
leaf() {
job_start leaf
dev leaf; l=$DEV
mkfs.btrfs -q -f -L leaf "$l"
mount -o noatime "$l" "$M"
put "$M/docs/gone.bin" 120000 gone
put "$M/docs/gone2.bin" 20000 gone2
put "$M/docs/tiny.txt" 500 tiny
put "$M/docs/stay.bin" 30000 stay
record leaf "$M/docs/gone.bin" "$M/docs/gone2.bin" "$M/docs/tiny.txt" "$M/docs/stay.bin"
sync -f "$M"
rm "$M/docs/gone.bin" "$M/docs/gone2.bin" "$M/docs/tiny.txt"
printf 'D|docs/gone.bin\nD|docs/gone2.bin\nD|docs/tiny.txt\n' >> "$OUT/leaf.manifest"
sync -f "$M"
for i in 1 2 3 4 5 6 7 8; do
    put "$M/later/f$i.bin" 5000 "later$i"
    sync -f "$M"
done
finish leaf "$l"
}
par leaf

# raid1 on two devices
raid1() {
job_start raid1
dev raid1-a; a=$DEV; dev raid1-b; b=$DEV
mkfs.btrfs -q -f -L raid1 -m raid1 -d raid1 "$a" "$b"
btrfs device scan "$a" "$b" > /dev/null
mount -o noatime "$a" "$M"
mkdir -p "$M/big"
tree_files "$M"
# shellcheck disable=SC2046
record raid1 $(tree_list "$M")
sync -f "$M"
mkdir -p "$M/snaps"; btrfs subvolume snapshot -r "$M" "$M/snaps/s1" > /dev/null; sync -f "$M"
tree_delete "$M"
sync -f "$M"
finish raid1 "$a" "$b"
}
par raid1
par_wait

# pack: deterministic names and order
cd "$OUT"
tar -S --sort=name --mtime='2026-01-01 00:00Z' --owner=0 --group=0 --numeric-owner --transform 's,^,undelete-btrfs/,' -cf - *.img *.manifest *.check \
    | xz -9e -T1 > "$DEST/btrfs-undelete-images.tar.xz"
ls -l "$DEST/btrfs-undelete-images.tar.xz"
{
    for f in *.img *.manifest; do sha256sum "$f"; done
    (cd "$DEST" && sha256sum btrfs-undelete-images.tar.xz)
} > "$DEST/MANIFEST.sha256"
