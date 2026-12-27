#!/usr/bin/env bash
# Builds the forensic container fixtures (E01/Ex01, AFF/AFM, AFF4) of one small
# ext4 disk, each file written by a real tool and checked by it.
#
#   target/images/container-forensic/container-forensic.tar.xz  unpacks into container-forensic/
#   (or $RAWFS_FIXTURES_OUT/container-forensic/)
#   container-forensic/raw.img         the 6 MiB ext4 disk every image holds
#   container-forensic/disks.sha256    SHA-256 of the disk each image file shows: `<sha256>  <file>`
#   container-forensic/files.sha256    SHA-256 of the files inside raw.img: `<sha256>  <size>  <path>`
#
# Tools (all must be on the PATH, except EWF2_BIN):
#   mke2fs/e2fsck (e2fsprogs), ewfacquire/ewfverify/ewfexport (ewf-tools 20140814),
#   affconvert/affcrypto/affcat (afflib-tools 3.7.20), python3 with pyaff4,
#   python-snappy and lz4, xz.
#   AFF4IMAGER = aff4imager of c-aff4, built from source.
#   EWF2_BIN = folder with ewfacquire/ewfexport of libewf 20240506 or newer built from
#   source (the Ubuntu one cannot write Ex01); LD_LIBRARY_PATH must reach its libewf.
#
# Usage: fixtures/container-forensic/gen.sh   (BASE_OUT=dir keeps the work there)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/container-forensic}"
# both as tools/install_judges.sh libewf caff4 leaves them
EWF2_BIN="${EWF2_BIN:-/usr/local/ewf2/bin}"
[ -x "$EWF2_BIN/ewfacquire" ] || { echo "no libewf built from source in $EWF2_BIN (tools/install_judges.sh libewf)"; exit 1; }
AFF4IMAGER="${AFF4IMAGER:-$(command -v aff4imager)}" || { echo "no aff4imager (tools/install_judges.sh caff4)"; exit 1; }
export SOURCE_DATE_EPOCH=1700000000 E2FSPROGS_FAKE_TIME=1700000000
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/container-forensic"; mkdir -p "$DEST"
source "$ROOT/tools/par.sh"
rm -rf "$OUT"
W="$OUT/container-forensic"
mkdir -p "$W" "$OUT/tree/data" "$OUT/tree/sub/deep" "$OUT/scratch/lines"

# ---- the disk: ext4 with a few files of deterministic, compressible data -----
python3 -I - "$OUT/tree" "$ROOT/tools/base" <<'PY'
import sys
sys.path.insert(0, sys.argv[2])
from data import blob
t = sys.argv[1]
open(f"{t}/readme.txt", "w").write("forensic container fixture\n")
open(f"{t}/data/blob1.bin", "wb").write(blob("forensic-1", 1300007))
open(f"{t}/data/blob2.bin", "wb").write(blob("forensic-2", 400003))
open(f"{t}/sub/deep/hello.txt", "w").write("hello from an evidence image\n")
PY
find "$OUT/tree" -exec touch -d @1700000000 {} +
mke2fs -q -F -t ext4 -b 1024 -I 256 -L EVIDENCE -U 11111111-2222-3333-4444-555555555555 \
  -E hash_seed=66666666-7777-8888-9999-000000000000,lazy_itable_init=0 \
  -O ^metadata_csum,^orphan_file -d "$OUT/tree" "$W/raw.img" 6M
e2fsck -fn "$W/raw.img" >/dev/null
RAW=$(sha256sum "$W/raw.img" | cut -d' ' -f1)
( cd "$OUT/tree" && find . -type f | sort | while read -r f; do
    echo "$(sha256sum "$f" | cut -d' ' -f1)  $(stat -c %s "$f")  ${f#./}"; done ) > "$W/files.sha256"

DISKS="$W/disks.sha256"; : > "$DISKS"
disk() { echo "$RAW  $1" >> "$DISKS"; }
# jobs run side by side: each leaves its line in scratch/lines, added in a fixed order
line() { echo "$2  $3" > "$OUT/scratch/lines/$1"; }
collect() { local n; for n in "$@"; do cat "$OUT/scratch/lines/$n" >> "$DISKS"; done; }

# ---- E01 / Ex01 ---------------------------------------------------------------
ewf() { # ewf NAME ACQUIRE-BIN ARGS...   (judged by ewfverify and ewfexport)
  local name=$1 bin=$2; shift 2
  "$bin/ewfacquire" -u -q -t "$W/$name" "$@" "$W/raw.img" >/dev/null
  local first; first=$(ls "$W/$name".[EeSs]*01 | head -1)
  "$bin/ewfverify" -q "$first" >/dev/null
  "$bin/ewfexport" -u -q -f raw -t "$OUT/scratch/x-$name" "$first" >/dev/null 2>&1 || true
  [ "$(sha256sum "$OUT/scratch/x-$name.raw" | cut -d' ' -f1)" = "$RAW" ] || { echo "ewfexport differs for $name"; exit 1; }
  rm -f "$OUT/scratch/x-$name.raw"
  line "$name" "$RAW" "$(basename "$first")"
}
SYS=/usr/bin
E01=()
e01() { E01+=("$1"); local n=$1; shift; par ewf "$n" $SYS "$@"; }
e01 e01-encase6-fast  -f encase6 -c fast -b 64
e01 e01-encase6-best  -f encase6 -c best -b 128
e01 e01-encase6-empty -f encase6 -c empty-block
e01 e01-encase6-seg   -f encase6 -c none -S 1048576
e01 e01-encase7       -f encase7 -c fast
e01 e01-encase5       -f encase5 -c fast -b 32
e01 e01-encase4       -f encase4 -c fast
e01 e01-encase2       -f encase2 -c best
e01 e01-ftk           -f ftk -c fast
e01 e01-linen6        -f linen6 -c fast
e01 e01-ewfx          -f ewfx -c fast
e01 e01-ewf           -f ewf -c fast
e01 e01-smart         -f smart -c fast
e01 e01-smart-seg     -f smart -c none -S 1048576
par_wait
collect "${E01[@]}"
# Ex01. libewf 20240506 writes the pattern-fill chunks (empty blocks) in a layout its own
# reader does not read (see tools/ewf2_pattern_spec.py), so ewfverify cannot judge those
# files: the disk they show is the raw one (the MD5 inside agrees), and ewfverify judges
# the spec-layout copy and the dense disk (no empty block) below.
for v in "deflate -c deflate:fast" "none -c none"; do
  set -- $v; n=$1; shift
  par "$EWF2_BIN/ewfacquire" -u -q -t "$W/ex01-$n" -f encase7-v2 "$@" "$W/raw.img" >/dev/null
done
par_wait
disk ex01-deflate.Ex01
disk ex01-none.Ex01
python3 -I "$ROOT/tools/ewf2_pattern_spec.py" "$W/ex01-deflate.Ex01" "$W/ex01-spec.Ex01"
"$EWF2_BIN/ewfverify" -q "$W/ex01-spec.Ex01" >/dev/null
disk ex01-spec.Ex01
python3 -I - "$OUT/scratch/dense.img" "$ROOT/tools/base" <<'PY'
import sys
sys.path.insert(0, sys.argv[2])
from data import blob
open(sys.argv[1], "wb").write(blob("dense", 6 * 1024 * 1024))
PY
DENSE=$(sha256sum "$OUT/scratch/dense.img" | cut -d' ' -f1)
dense() { # dense NAME ARGS...
  local n=$1; shift
  "$EWF2_BIN/ewfacquire" -u -q -t "$W/ex01-$n" -f encase7-v2 "$@" "$OUT/scratch/dense.img" >/dev/null
  local first; first=$(ls "$W/ex01-$n".Ex01)
  "$EWF2_BIN/ewfverify" -q "$first" >/dev/null
  rm -f "$OUT/scratch/x-$n.raw"; "$EWF2_BIN/ewfexport" -u -q -f raw -t "$OUT/scratch/x-$n" "$first" >/dev/null 2>&1
  [ "$(sha256sum "$OUT/scratch/x-$n.raw" | cut -d' ' -f1)" = "$DENSE" ] || { echo "ewfexport differs for $n"; exit 1; }
  rm -f "$OUT/scratch/x-$n.raw"
  line "ex01-$n" "$DENSE" "ex01-$n.Ex01"
}
par dense dense-deflate -c deflate:fast
par dense dense-none -c none
par dense dense-seg -c none -S 1048576 -b 128
par_wait
collect ex01-dense-deflate ex01-dense-none ex01-dense-seg
# libewf reads and writes zlib only: the bzip2 method (EWF2 compression 2) comes from rewriting
# the uncompressed dense file with tools/ewf2_bzip2.py, which decodes every chunk it packs
# with Python's bz2 and prints the SHA-256 of what it packed.
BZ=$(python3 -I "$ROOT/tools/ewf2_bzip2.py" "$W/ex01-dense-none.Ex01" "$W/ex01-dense-bzip2.Ex01")
[ "$BZ" = "$DENSE" ] || { echo "bzip2 conversion differs"; exit 1; }
echo "$DENSE  ex01-dense-bzip2.Ex01" >> "$DISKS"

# ---- AFF / AFM ----------------------------------------------------------------
aff() { # aff NAME AFFCONVERT-ARGS...   (judged by affcat)
  local name=$1; shift
  local a="$OUT/scratch/a-$name"
  rm -rf "$a"; mkdir "$a"
  cp "$W/raw.img" "$a/$name.raw"
  ( cd "$a" && affconvert -q "$@" "$name.raw" >/dev/null )
  if [ -f "$a/$name.aff" ]; then
    [ "$(affcat "$a/$name.aff" | sha256sum | cut -d' ' -f1)" = "$RAW" ] || { echo "affcat differs for $name"; exit 1; }
    cp "$a/$name.aff" "$W/"; line "$name" "$RAW" "$name.aff"
  else
    cp "$a/$name.afm" "$a/$name.000" "$W/"; line "$name" "$RAW" "$name.afm"
  fi
  rm -rf "$a"
}
AFF=()
affq() { AFF+=("$1"); par aff "$@"; }
affq aff-zlib-16m
affq aff-zlib-64k   -s64k
affq aff-zlib-best  -s1m -X9
affq aff-lzma-64k   -L -s64k
affq aff-lzma-16m   -L
affq aff-plain-64k  -x -s64k
affq aff-meta       -a afm
par_wait
collect "${AFF[@]}"
# An encrypted AFF: affcrypto 3.7.20 overwrites the file header, which is put back.
cp "$W/aff-zlib-64k.aff" "$OUT/scratch/enc.aff"
affcrypto -e -N fixturepw "$OUT/scratch/enc.aff" >/dev/null
printf 'AFF10\r\n\0' | cat - "$OUT/scratch/enc.aff" > "$W/aff-encrypted.aff"
affcrypto -p fixturepw "$W/aff-encrypted.aff" >/dev/null

# ---- AFF4 ---------------------------------------------------------------------
python3 -I "$ROOT/tools/make_aff4_fixtures.py" "$W/raw.img" "$W" > "$OUT/scratch/aff4.list"
# pyaff4 judges the variants it can read (it cannot read lz4 blocks written by python-lz4,
# deflate streams, or a stream without an image object); python-snappy/lz4/zlib wrote the others.
judge4() { # judge4 NAME
  local n=$1 got
  case $n in
    aff4-map-zlib|aff4-map-snappy|aff4-map-stored|aff4-map-snappy-zip64|aff4-symbolic-zlib)
      got=$(python3 -I "$ROOT/tools/aff4_judge.py" "$W/$n.aff4" 2>/dev/null | tail -1 | cut -d' ' -f2)
      [ "$got" = "$2" ] || { echo "pyaff4 differs for $n"; exit 1; } ;;
    aff4-gaps-zlib)   # pyaff4 ends a map at its last range: it must agree on that prefix
      set -- $(python3 -I "$ROOT/tools/aff4_judge.py" "$W/$n.aff4" 2>/dev/null | tail -1)
      [ "$(head -c "$1" "$W/raw.img" | sha256sum | cut -d' ' -f1)" = "$2" ] || { echo "pyaff4 differs for $n"; exit 1; } ;;
  esac
}
AFF4=()
while read -r n h; do
  # every image holds raw.img, except the symbolic one, with a disk of its own
  [ "$n" = aff4-symbolic-zlib ] || [ "$h" = "$RAW" ] || exit 1
  AFF4+=("$n $h")
  par judge4 "$n" "$h"
done < "$OUT/scratch/aff4.list"
par_wait
for e in "${AFF4[@]}"; do echo "${e#* }  ${e% *}.aff4" >> "$DISKS"; done
# An image written by aff4imager of c-aff4 (github.com/Velocidex/c-aff4), whose
# information.turtle names its streams relative to @base. The chunks are decoded
# back with python-snappy from the bevy index.
( cd "$OUT" && "$AFF4IMAGER" -t --relative -i container-forensic/raw.img -o "$W/aff4-imager-snappy.aff4" -c snappy )
IM=$(python3 -I - "$W/aff4-imager-snappy.aff4" <<'PY'
import hashlib, struct, sys, zipfile, snappy
z = zipfile.ZipFile(sys.argv[1])
p = "container-forensic/raw.img/00000000"
data, idx = z.read(p), z.read(p + ".index")
out = b""
for off, n in struct.iter_unpack("<QI", idx):
    c = data[off:off + n]
    out += c if n == 32768 else snappy.decompress(c)
print(hashlib.sha256(out).hexdigest())
PY
)
[ "$IM" = "$RAW" ] || { echo "aff4imager image differs"; exit 1; }
disk aff4-imager-snappy.aff4

# ---- pack ---------------------------------------------------------------------
( cd "$OUT" && find container-forensic -type f | sort | xargs sha256sum ) > "$OUT/MANIFEST.sha256"
rm -f "$DEST/container-forensic.tar.xz"
tar -C "$OUT" --sort=name --mtime=@1700000000 --owner=0 --group=0 --numeric-owner \
  -cf - container-forensic | xz -9e > "$DEST/container-forensic.tar.xz"
{ cat "$OUT/MANIFEST.sha256"; ( cd "$DEST" && sha256sum container-forensic.tar.xz ); } > "$DEST/MANIFEST.sha256"
echo "raw disk sha256: $RAW"; ls -la "$DEST"
