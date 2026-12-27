#!/bin/bash
# make_test_images_apfs.sh — APFS fixtures for tests/all/apfs_*.rs.
#
# Output: ${RAWFS_FIXTURES_OUT:-target/images}.
#   apfs-mac/*.bin                 containers made by macOS (test data of the
#                                  dissect.apfs project, AGPL; downloaded,
#                                  never shipped): compression, encryption,
#                                  snapshots, case variants, corrupt
#                                  checkpoints, a 512 MiB file.
#   apfs-kernel-*.img              containers made by mkapfs and filled by the
#                                  linux-apfs-rw kernel module in the Linux VM,
#                                  with a JSON manifest of what they hold.
#
# Usage: tools/make_test_images_apfs.sh [mac] [kernel]   (default: both)
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -eo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
HERE=$ROOT/tools
. "$HERE/make_test_images_common.sh"
. "$HERE/par.sh"
recipe_out
FIX=$OUT
mkdir -p "$FIX/apfs-mac"
want() { [ $# -eq 0 ] || [[ " $* " == *" $1 "* ]]; }
WHAT="$*"

if [ -z "$WHAT" ] || [[ " $WHAT " == *" mac "* ]]; then
  URL=https://media.githubusercontent.com/media/fox-it/dissect.apfs/main/tests/_data
  fetch() {
    [ -s "$(recipe_input "apfs-mac/$1.bin")" ] && return 0
    local tmp="${FIX:?}/apfs-mac/$1.bin.tmp"
    curl -sSfL "$URL/$1.bin.gz" | gunzip | dd of="$tmp" bs=1M iflag=fullblock conv=sparse status=none \
      && mv "$tmp" "$FIX/apfs-mac/$1.bin" \
      || { rm -f "${tmp:?}"; echo "could not fetch $1"; }
  }
  PAR_WAS=$PAR; PAR=4   # downloads wait for the network, not the processors
  for f in case_insensitive case_sensitive case_insensitive_beta case_sensitive_beta \
           encrypted snapshot large jhfs_converted corrupt; do
    par fetch "$f"
  done
  par_wait; PAR=$PAR_WAS
fi

if [ -z "$WHAT" ] || [[ " $WHAT " == *" kernel "* ]]; then
  JOB=$(mktemp -d /tmp/apfsfix.XXXXXX)
  cp "$ROOT/tools/apfs_manifest.py" "$JOB/manifest.py"
  cat > "$JOB/populate.py" <<'PY'
# Fills a mounted APFS volume (the manifest is made by manifest.py).
import os, sys, random, stat
top = sys.argv[1]
r = random.Random(1234)
def data(n): return r.getrandbits(32 * n).to_bytes(4 * n, 'little')[3::4] if n < 65536 else r.randbytes(n)
def w(p, b):
    with open(os.path.join(top, p), "wb") as f: f.write(b)
os.makedirs(os.path.join(top, "dir/sub/deeper/deepest"))
for n in (0, 1, 100, 4095, 4096, 4097, 65536, 1000000):
    w(f"dir/size_{n}", data(n))
w("dir/sub/deeper/deepest/leaf.txt", b"deep leaf\n")
w("big.bin", r.randbytes(20 << 20))
with open(os.path.join(top, "sparse.bin"), "wb") as f:
    f.write(b"A" * 5000); f.seek(8 << 20); f.write(b"B" * 3000); f.truncate(12 << 20)
os.makedirs(os.path.join(top, "many"))
for i in range(3000):
    w(f"many/file_{i:05d}_{'x' * (i % 40)}", f"{i}\n".encode())
for name in ["café", "caféx", "Ünïcödé", "日本語のファイル", "ẞig", "\U0001F600 smile", "ﬁ ligature", "Ωmega"]:
    w(name, name.encode())
w("hard_a", b"linked content\n")
os.link(os.path.join(top, "hard_a"), os.path.join(top, "dir/hard_b"))
os.link(os.path.join(top, "hard_a"), os.path.join(top, "dir/sub/hard_c"))
os.symlink("dir/size_100", os.path.join(top, "link_rel"))
os.symlink("/nonexistent/" + "t" * 900, os.path.join(top, "link_long"))
os.mkfifo(os.path.join(top, "fifo"))
os.mknod(os.path.join(top, "chardev"), 0o644 | stat.S_IFCHR, os.makedev(1, 3))
w("xattrs", b"has attributes\n")
os.setxattr(os.path.join(top, "xattrs"), "osx.small", b"small value")
os.setxattr(os.path.join(top, "xattrs"), "osx.large", data(20000))
os.setxattr(os.path.join(top, "dir"), "osx.on_dir", b"dir attribute")
os.chmod(os.path.join(top, "dir/size_1"), 0o4751)
os.chown(os.path.join(top, "dir/size_100"), 1234, 5678)
os.makedirs(os.path.join(top, "empty_dir"))
PY
  cat > "$JOB/guest.sh" <<GUEST
[ -n "\${BASH_VERSION:-}" ] || exec bash "\$0"
set -x
cd $JOB
${RECIPE_PAR:+PAR=$RECIPE_PAR}
. $ROOT/tools/par.sh
MK=$RAWFS_WORK/ref/apfs/apfsprogs/mkapfs/mkapfs
CK=$RAWFS_WORK/ref/apfs/apfsprogs/apfsck/apfsck
build() {
  set -e
  name=\$1; opts=\$2; mnt=/mnt/a-\$1
  img=$FIX/apfs-kernel-\$name.img
  rm -f \$img; truncate -s 256M \$img
  \$MK -L "Kernel \$name" \$opts \$img
  mkdir -p \$mnt
  mount -o loop,readwrite -t apfs \$img \$mnt
  python3 populate.py \$mnt
  python3 manifest.py \$mnt $FIX/apfs-kernel-\$name.tsv
  umount \$mnt
  rc=0; \$CK -w \$img || rc=\$?; echo "apfsck \$name: \$rc"
}
par build ci ""
par build cs "-s"
par build csz "-s -z"
par_wait
GUEST
  $RAWFS_WORK/vm2/vmq.sh "$JOB/guest.sh" 2>&1 | tail -40
  rm -rf "$JOB"
fi
