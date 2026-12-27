#!/usr/bin/env bash
# Builds the container fixtures (read and write tests in tests/all/container_dmg.rs).
#
#   container-dmg-local.tar.xz   unpacks into container-dmg-local/ and container-dmg-small/
#   container-dmg-mac.tar.xz     unpacks into container-dmg-mac/
#
# LOCAL images: tools/make_dmg_local.py wraps raw HFS+ disks in every layout the
# program reads: UDIF with raw / zlib / bzip2 (the `bzip2` tool) / LZFSE (Apple's
# `lzfse` tool, https://github.com/lzfse/lzfse) / ADC chunks, an XML table or a
# classic resource-fork table, with and without a GPT around the volume, real
# CRC-32 checksums; a sparse bundle (v1 and v2) and sparse images (one with more
# than 1008 bands, whose header is longer than 4096 bytes). DISKS.sha256 holds
# the SHA-256 of the disk each file must read as.
#   container-dmg-local: hfsplus-decmpfs.img (fixtures/hfsplus), and
#                        hfsplus-linux-j.img for many.sparseimage
#   container-dmg-small: a 16 MiB journaled volume from `mkfs.hfsplus -J` (hfsprogs),
#                        for the power-cut tests
# MAC images: made by hdiutil of a real macOS (GitHub macOS runner,
# .github/workflows/macos.yml, script macos-make_dmg.sh next to this file): UDRW, UDZO (zlib
# levels 6 and 9), UDBZ, ULFO, UDTO, sparse bundles (default and 1 MiB bands),
# sparse images, HFS+ and APFS, a 3 GiB sparse image and bundle, an APM disk
# (`-layout SPUD`), an LZMA image (ULMO, read as an error) and an encrypted one.
# Per image: SHA-256 of the whole disk (dd of the attached device) and of
# `hdiutil convert -format UDTO`, SHA-256 of every file of the mounted volume,
# `hdiutil verify` and `hdiutil imageinfo`.
#
#   macos-judge_dmg.sh judges what the program wrote (hdiutil verify, fsck_hfs,
#   fsck_apfs, file hashes): RAWFS_JUDGE_OUT=DIR cargo test --test all
#   mac_made_containers; tar the folder into judge-dmg/written.tar.gz
#   next to this file, commit it and run the workflow with
#   script=fixtures/container-dmg/macos-judge_dmg.sh.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
FX="$ROOT/fixtures"
OUT="${BASE_OUT:-$ROOT/.base-work/container-dmg}"
LZFSE="${LZFSE:-lzfse}"
export LZFSE
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/container-dmg"
source "$ROOT/tools/par.sh"
rm -rf "$OUT"; mkdir -p "$OUT/stored" "$DEST"
# input(): an image made earlier in the new output folder, else the stored one
input() {
  local f="$FIXOUT/hfsplus/$1"
  [ -f "$f" ] && { echo "$f"; return; }
  [ -f "$OUT/stored/$1" ] || tar -C "$OUT/stored" -xf "$FX/hfsplus/hfsplus-images.tar.xz" "$1"
  echo "$OUT/stored/$1"
}
py="python3 -I $ROOT/tools/make_dmg_local.py"
local_part() {
  PAR_PIDS=()
  # unpack before the parallel parts start
  local dec linux
  dec=$(input hfsplus-decmpfs.img); linux=$(input hfsplus-linux-j.img)
  par $py "$dec" "$OUT/container-dmg-local" "$linux"
  small() {
    truncate -s 16M "$OUT/small.img"
    mkfs.hfsplus -J -v SMALL "$OUT/small.img" >/dev/null
    $py "$OUT/small.img" "$OUT/container-dmg-small"
    rm "$OUT/small.img"
  }
  par small
  par_wait
  tar -C "$OUT" -cf - container-dmg-local container-dmg-small | xz > "$DEST/container-dmg-local.tar.xz"
}
# The Mac part: download the artifact `mac-out` of the workflow run into
# $MAC_OUT (macos-dmg-out/) and repack it:
mac_part() {
  mkdir -p "$OUT/container-dmg-mac"
  tar -xzf "$MAC_OUT/macos-dmg.tar.gz" -C "$OUT/container-dmg-mac"
  find "$OUT/container-dmg-mac" -name '._*' -delete
  tar -C "$OUT" -cf - container-dmg-mac | xz > "$DEST/container-dmg-mac.tar.xz"
}
par local_part
[ -z "${MAC_OUT:-}" ] || par mac_part
par_wait
for t in container-dmg-local.tar.xz container-dmg-mac.tar.xz; do
  d="$DEST"; [ -f "$d/$t" ] || d="$HERE"
  (cd "$d" && sha256sum "$t")
done > "$DEST/MANIFEST.sha256"
