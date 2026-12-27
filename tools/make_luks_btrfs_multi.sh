#!/bin/bash
# Host only (root, loop devices, btrfs mount, cryptsetup luksFormat, python3
# with `cryptography`): a two-device btrfs (data and metadata raid1) written
# by the kernel (mixed block groups, to stay small), each device then wrapped in its own LUKS2 container (own
# master key, same passphrase "correct horse battery"). Output:
# target/images/luks/luks-btrfs-{0,1}.img.gz and luks-btrfs.manifest.
set -e
HERE="$(cd "$(dirname "$0")" && pwd -P)"; ROOT="$(dirname "$HERE")"
# New images never go to fixtures/ (the stored ones): see RAWFS_FIXTURES_OUT.
NEW=$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")
OUT=$(realpath -m "${OUT:-$NEW/luks}")
case "$OUT/" in "$ROOT/fixtures/"*) echo "refusing to write under fixtures/: $OUT" >&2; exit 1;; esac
mkdir -p "$OUT"
TOOLS=$HERE
. "$HERE/par.sh"
MAN=$ROOT/tools/base/zfs_manifest.py
T=$(mktemp -d); PASS="correct horse battery"
SIZE=$((100*1024*1024))
for i in 0 1; do truncate -s $SIZE $T/p$i.img; done
L0=$(losetup -f --show $T/p0.img); L1=$(losetup -f --show $T/p1.img)
mkfs.btrfs -q -f -M -d raid1 -m raid1 -L lbm $L0 $L1
btrfs device scan >/dev/null 2>&1 || true
mkdir -p $T/m; mount $L0 $T/m
python3 -I - $T/m <<'PY'
import random, sys, os
d = sys.argv[1]
os.makedirs(d + "/sub/deeper")
for i in range(8):
    open(f"{d}/sub/f{i}.bin", "wb").write(random.Random(i).randbytes(40000 + i * 31337))
open(d + "/sub/deeper/hello.txt", "wb").write(b"hello multi luks")
PY
sync
python3 "$MAN" $T/m "$OUT/luks-btrfs.manifest" 2>/dev/null || true
umount $T/m; losetup -d $L0; losetup -d $L1
wrap() {
  local i=$1 img lk poff off len
  img=$T/p$i.img; lk=$T/l$i.img
  truncate -s $((SIZE + 20*1024*1024)) $lk
  printf %s "$PASS" | cryptsetup luksFormat --batch-mode --key-file - --type luks2 --luks2-keyslots-size 524288 --luks2-metadata-size 16384 --sector-size 512 --pbkdf pbkdf2 --pbkdf-force-iterations 1000 $lk
  printf %s "$PASS" | cryptsetup luksDump --dump-volume-key --volume-key-file "$T/mk$i" --key-file - "$lk" >/dev/null
  poff=$(python3 -I - "$lk" <<'PY'
import sys,struct,json
b=open(sys.argv[1],'rb').read(1<<20)
hs=struct.unpack('>Q',b[8:16])[0]; j=b[4096:hs].split(b'\0')[0]
print(json.loads(j)['segments']['0']['offset'])
PY
)
  # Only the 1 MiB chunks that hold something are encrypted: the rest of the
  # container stays a hole (the free space of a file system may hold anything).
  # one call of the cipher per run of chunks in use ("offset length" in MiB)
  python3 -I - "$img" $((SIZE / 1048576)) > "$T/runs$i" <<'PY'
import sys
f = open(sys.argv[1], "rb")
n, start = int(sys.argv[2]), None
for c in range(n + 1):
    used = c < n and any(f.read(1048576))
    if used and start is None: start = c
    if not used and start is not None:
        print(start, c - start); start = None
PY
  while read -r off len; do
    dd if="$img" of="$T/chunk$i" bs=1048576 skip=$off count=$len 2>/dev/null
    python3 -I "$TOOLS/luks_judge.py" enc "$lk" "$(od -An -tx1 -v "$T/mk$i" | tr -d ' \n')" xts-plain64 "$poff" 512 0 "$T/chunk$i" $((off * 1048576)) $((len * 1048576))
  done < "$T/runs$i"
  truncate -s $((poff + SIZE)) "$lk"
  gzip -9 -c "$lk" > "$OUT/luks-btrfs-$i.img.gz"
}
par wrap 0; par wrap 1
par_wait
rm -rf "$T"
ls -la "$OUT"/luks-btrfs-*
