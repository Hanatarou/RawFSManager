#!/usr/bin/env bash
# Builds every fixture image used by the tests. Output goes to
# ${RAWFS_FIXTURES_OUT:-target/images}/btrfs/.
# Requires e2fsprogs (mke2fs,
# debugfs, e2fsck) and btrfs-progs (mkfs.btrfs) on the PATH; CI installs
# both. Windows contributors can run this under WSL.
#
#   fixtures/disk-gui.img     GPT disk with two partitions (part-a ext4, part-b ext4 4K)
#   fixtures/ext4.img         standalone ext4 volume with a demo tree
#   fixtures/ext4-rw.img      writable copy of ext4.img (screenshots + tests)
#   fixtures/btrfs.img        btrfs volume populated from the same tree
#   fixtures/btrfs-rw.img     writable copy of btrfs.img
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
OUT="$FIXOUT/btrfs"
source "$ROOT/tools/par.sh"
export BASE_TOOLS="${BASE_TOOLS:-$ROOT/tools/base}"
mkdir -p "$OUT"
TMP="$OUT/.tree"
rm -rf "$TMP"; mkdir -p "$TMP/Documentos" "$TMP/Fotos" "$TMP/backup"

python3 - "$TMP" <<'EOF'
import os, sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob as cblob
root = sys.argv[1]

leiame = """Raw FS Manager - demo volume
=============================

This ext4 volume was created to demonstrate reading and writing Linux
filesystems from Windows without a driver and without mounting.

Folders:
  Documents/    contracts and spreadsheets
  Photos/       travel images
  backup/       compressed copy

Writes only work with the volume unmounted and write mode enabled.
"""
open(f"{root}/leiame.txt", "w", encoding="utf-8").write(leiame)

def blob(path, size, seed):
    with open(path, "wb") as f:
        f.write(cblob("demo-%d" % seed, size))

open(f"{root}/Documentos/anotacoes.txt", "w", encoding="utf-8").write(
    "Meeting 11/12: approve budget\nMeeting 11/19: review contract\n")
blob(f"{root}/Documentos/contrato-aluguel.pdf", 313_000, 1)
blob(f"{root}/Documentos/planilha-financas.xlsx", 84_000, 2)
blob(f"{root}/Fotos/foto-praia.jpg", 2_480_000, 3)
blob(f"{root}/Fotos/foto-cachoeira.jpg", 1_860_000, 4)
blob(f"{root}/Fotos/foto-serra.jpg", 2_150_000, 5)
blob(f"{root}/backup/backup-2025-11.tar.gz", 5_100_000, 6)
print("demo tree ready")
EOF

# ---- ext4 fixtures ---------------------------------------------------------
ext4_part() { # ext4_part IMAGE BLOCKSIZE LABEL SIZE [mke2fs args...]
  local img=$1 bs=$2 label=$3 size=$4; shift 4
  rm -f "$img"
  mke2fs -q -F -t ext4 -b "$bs" -I 256 -O ^metadata_csum,^orphan_file \
    -L "$label" "$@" "$img" "$size"
  e2fsck -f -y "$img" >/dev/null 2>&1 || true
}

# ---- GPT disk: part-a = ext4 1K, part-b = ext4 4K ---------------------------
ext4_all() {
  PAR_PIDS=()
  par ext4_part "$OUT/ext4.img" 1024 DATA 16M -d "$TMP"
  par ext4_part "$OUT/.partb.img" 4096 DATA4K 28M
  par_wait
  rm -f "$OUT/disk-gui.img"
  truncate -s 96M "$OUT/disk-gui.img"
  dd if="$OUT/ext4.img" of="$OUT/disk-gui.img" bs=1M oflag=seek_bytes seek=$((2048 * 512)) conv=notrunc,sparse status=none
  dd if="$OUT/.partb.img" of="$OUT/disk-gui.img" bs=1M oflag=seek_bytes seek=$((34816 * 512)) conv=notrunc,sparse status=none
  rm -f "$OUT/.partb.img"
  python3 "$ROOT/tools/make_gpt.py" "$OUT/disk-gui.img"
}

# ---- btrfs fixtures ----------------------------------------------------------
btrfs_all() {
  if command -v mkfs.btrfs >/dev/null 2>&1; then
    rm -f "$OUT/btrfs.img"
    mkfs.btrfs -q -f -L BTDEMO --rootdir "$TMP" --shrink "$OUT/btrfs.img" 256M 2>/dev/null \
      || mkfs.btrfs -q -f -L BTDEMO --rootdir "$TMP" "$OUT/btrfs.img"
    if command -v btrfs >/dev/null 2>&1; then
      btrfs check "$OUT/btrfs.img" >/dev/null
      echo "btrfs fixtures verified with btrfs check"
    fi
  else
    echo "mkfs.btrfs not found - btrfs fixtures skipped (install btrfs-progs)"
  fi
}

par ext4_all
par btrfs_all
par_wait

rm -rf "$TMP"
ls -la "$OUT"
