#!/bin/bash
# Makes Linux software RAID arrays (mdadm) of every level and superblock
# format the program reads, each holding an ext4 volume with a few files, and
# stores the members (target/images/md/md-<tag>-<i>.img.gz) with the tree of the
# files (md-<tag>.manifest there: path in hex, f, sha256). $1: another folder.
# <tag> = <level>-<metadata>: 12 is superblock 1.2, 10 is 1.0, 11 is 1.1, 09 is 0.90.
# Needs root, loop devices, mdadm and mke2fs; stops with a message otherwise.
set -e
RANDOM_SEED_TAG=0
for t in mdadm mke2fs losetup python3 gzip; do
  command -v $t >/dev/null || { echo "skipping: $t is missing"; exit 0; }
done
[ "$(id -u)" = 0 ] || { echo "skipping: needs root"; exit 0; }
HERE="$(cd "$(dirname "$0")" && pwd -P)"; ROOT="$(dirname "$HERE")"
# New images never go to fixtures/ (the stored ones): see RAWFS_FIXTURES_OUT.
NEW=$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")
OUT=$(realpath -m "${1:-$NEW/md}")
case "$OUT/" in "$ROOT/fixtures/"*) echo "refusing to write under fixtures/: $OUT" >&2; exit 1;; esac
mkdir -p "$OUT"
. "$HERE/par.sh"
export BASE_TOOLS="${BASE_TOOLS:-$HERE/base}"
TOP=$(mktemp -d /tmp/mdmk.XXXXXX)
loops=()
release() {
  umount "$W/mnt" 2>/dev/null || true
  mdadm --stop "$MD" 2>/dev/null || true
  for l in "${loops[@]}"; do losetup -d "$l" 2>/dev/null || true; done
}
trap 'rm -rf "$TOP"' EXIT
# make_one SEED tag level metadata members args...: a job with its own array
# node, work folder and loop devices (the array's stored name stays rawfs_mk)
make_one() {
  seed=$1; tag=$2; level=$3; meta=$4; n=$5; shift 5
  W=$TOP/$tag; MD=/dev/md/rawfs_mk_$tag; mkdir -p "$W"; trap release EXIT
  loops=(); files=()
  for i in $(seq 0 $((n - 1))); do
    f=$W/m$i.img; rm -f "$f"; truncate -s 24M "$f"
    loops+=("$(losetup -f --show "$f")"); files+=("$f")
  done
  name=(); [ "$meta" = 0.90 ] || name=(--name=rawfs_mk)
  mdadm --create "$MD" --run --force --level=$level --metadata=$meta \
        --raid-devices=$n --uuid=6d647261:69640000:00000000:0000$(printf %04x $seed) "${name[@]}" "$@" "${loops[@]}" >/dev/null
  mdadm --wait "$MD" 2>/dev/null || true
  mke2fs -q -t ext4 -F -b 4096 -U 6d640000-0000-4000-8000-000000000001 -E hash_seed=6d640000-0000-4000-8000-000000000002 "$MD"
  mkdir -p "$W/mnt"; mount "$MD" "$W/mnt"
  python3 - "$W/mnt" <<'PY'
import os, sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob
r = sys.argv[1]
def w(p, n, seed):
    os.makedirs(os.path.dirname(os.path.join(r, p)), exist_ok=True)
    with open(os.path.join(r, p), "wb") as f:
        f.write(blob("md%d" % seed, n))
w("a.bin", 100_000, 1); w("b.bin", 3_000, 2); w("big.bin", 2_500_000, 3)
w("d1/x", 70_000, 4); w("d1/d2/y", 9_000, 5)
for i in range(40):
    w("many/f%02d" % i, 500 + 97 * i, 100 + i)
PY
  sync; umount "$W/mnt"
  mount -o ro "$MD" "$W/mnt"
  python3 -I - "$W/mnt" > "$OUT/md-$tag.manifest" <<'PY'
import hashlib, os, sys
root = sys.argv[1]
for d, dirs, names in os.walk(root):
    dirs.sort()
    for n in sorted(names):
        p = os.path.join(d, n)
        rel = os.path.relpath(p, root)
        if rel.startswith("lost+found") or os.path.islink(p):
            continue
        h = hashlib.sha256(open(p, "rb").read()).hexdigest()
        print(f"{rel.encode().hex()}\tf\t{h}")
PY
  umount "$W/mnt"
  mdadm --stop "$MD"
  for l in "${loops[@]}"; do losetup -d "$l"; done
  loops=()
  for i in $(seq 0 $((n - 1))); do
    gzip -9 -c "${files[$i]}" > "$OUT/md-$tag-$i.img.gz"
  done
  echo "made $tag"
}
# The UUID's last digits count the arrays made, in the order of this list.
NEW_JOBS=(); OLD_JOBS=()
add() {
  [ -z "${ONLY:-}" ] || [ "$ONLY" = "$1" ] || return 0
  RANDOM_SEED_TAG=$((RANDOM_SEED_TAG + 1))
  if [ "$3" = 0.90 ]; then OLD_JOBS+=("$RANDOM_SEED_TAG $*"); else NEW_JOBS+=("$RANDOM_SEED_TAG $*"); fi
}
add raid1-12   1  1.2 2
add raid1-09   1  0.90 2
add raid0-12   0  1.2 3 --chunk=64
add raid5-12   5  1.2 4 --chunk=64 --bitmap=none
add raid5-10   5  1.0 4 --chunk=128 --bitmap=none
add raid5-09   5  0.90 3 --chunk=64 --bitmap=none --layout=right-asymmetric
add raid6-12   6  1.2 5 --chunk=64 --bitmap=none
add raid10-12  10 1.2 4 --chunk=64 --layout=n2 --bitmap=none
add raid4-12   4  1.2 3 --chunk=64 --bitmap=none
add linear-12  linear 1.2 3

# A 0.90 superblock records the md minor number: those go first, one at a
# time, so each gets the first free one as before. The rest run side by side.
for j in "${OLD_JOBS[@]}"; do par make_one $j; par_wait; done
for j in "${NEW_JOBS[@]}"; do par make_one $j; done
par_wait
