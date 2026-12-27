#!/usr/bin/env bash
# Builds every fixture image used by the tests. Output goes to
# ${RAWFS_FIXTURES_OUT:-target/images}.
# Requires e2fsprogs (mke2fs,
# debugfs, e2fsck) and btrfs-progs (mkfs.btrfs) on the PATH; CI installs
# both. Windows contributors can run this under WSL.
#
#   disk-gui.img             GPT disk with two partitions (part-a ext4, part-b ext4 4K)
#   ext4.img                 standalone ext4 volume with a demo tree
#   ext4-rw.img              writable copy of ext4.img (screenshots + tests)
#   btrfs.img                btrfs volume populated from the same tree
#   btrfs-rw.img             writable copy of btrfs.img
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/make_test_images_common.sh"
. "$HERE/par.sh"
recipe_out
TMP="$OUT/.tree"
rm -rf "$TMP"; mkdir -p "$TMP/Documentos" "$TMP/Fotos" "$TMP/backup"

python3 - "$TMP" <<'EOF'
import os, random, sys
root = sys.argv[1]
random.seed(7)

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
    r = random.Random(seed)
    with open(path, "wb") as f:
        while size > 0:
            n = min(size, 1 << 20)
            f.write(r.randbytes(n))
            size -= n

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

ext4_images() {
# ---- ext4 fixtures ---------------------------------------------------------
mke2fs -q -F -t ext4 -b 1024 -I 256 -O ^metadata_csum,^orphan_file \
  -L DATA -d "$TMP" "$OUT/ext4.img" 16M
e2fsck -f -y "$OUT/ext4.img" >/dev/null 2>&1 || true
cp --sparse=always "$OUT/ext4.img" "$OUT/ext4-rw.img"

# ---- GPT disk: part-a = ext4 1K, part-b = ext4 4K ---------------------------
mke2fs -q -F -t ext4 -b 4096 -I 256 -O ^metadata_csum,^orphan_file \
  -L DATA4K "$OUT/.partb.img" 28M
e2fsck -f -y "$OUT/.partb.img" >/dev/null 2>&1 || true
rm -f "${OUT:?}/disk-gui.img"; truncate -s 96M "$OUT/disk-gui.img"
dd if="$OUT/ext4.img" of="$OUT/disk-gui.img" bs=512 seek=2048 conv=notrunc,sparse status=none
dd if="$OUT/.partb.img" of="$OUT/disk-gui.img" bs=512 seek=34816 conv=notrunc,sparse status=none
rm -f "$OUT/.partb.img"
python3 "$HERE/make_gpt.py" "$OUT/disk-gui.img"

}

btrfs_images() {
# ---- btrfs fixtures ----------------------------------------------------------
if command -v mkfs.btrfs >/dev/null 2>&1; then
  mkfs.btrfs -q -f -L BTDEMO --rootdir "$TMP" --shrink "$OUT/btrfs.img" 256M 2>/dev/null \
    || mkfs.btrfs -q -f -L BTDEMO --rootdir "$TMP" "$OUT/btrfs.img"
  cp --sparse=always "$OUT/btrfs.img" "$OUT/btrfs-rw.img"
  if command -v btrfs >/dev/null 2>&1; then
    btrfs check "$OUT/btrfs.img" >/dev/null
    echo "btrfs fixtures verified with btrfs check"
  fi
else
  echo "mkfs.btrfs not found - btrfs fixtures skipped (install btrfs-progs)"
fi
}

par ext4_images
par btrfs_images
par_wait

rm -rf "${TMP:?}"
ls -la "$OUT"
