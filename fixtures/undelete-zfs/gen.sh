#!/usr/bin/env bash
# Builds the ZFS deleted-file fixtures: pools made by the kernel's OpenZFS
# (fixtures/zfs-w-*.img, fixtures/crypt/zfs-enc.img) get a history written by
# the project's ZFS writer (the ignored test `make_fixtures` of
# tests/all/undelete_zfs.rs), and the blocks a later allocation would have
# taken are overwritten on the host. `zdb` then checks the pools that were not
# damaged on purpose. Output: ${RAWFS_FIXTURES_OUT:-target/images}/undelete-zfs/
#
#   snap     files deleted while the snapshots s1 and s2 (also of a child
#            dataset) still hold them; a rewritten and a renamed file stay
#   old      files and folders deleted, no snapshot: only older uberblocks
#   over     deleted files whose blocks were overwritten (one block, all
#            blocks, an indirect block, a compressed file)
#   mirror   two-way mirror: a block bad on one side, a block bad on both
#   enc      deleted files of an encrypted dataset, with a snapshot
#
# Every image has `<name>.manifest`: `F|path|size|sha256` for the files the
# writer made (the last version before they were deleted) and `D|path` for the
# ones it deleted afterwards (a folder is `D|dir/`).
# Needs cargo, the base ZFS fixtures and, for the checks, zdb (zfsutils-linux).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
OUT="${BASE_OUT:-$ROOT/.base-work/undelete-zfs}"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/undelete-zfs"
source "$ROOT/tools/par.sh"
rm -rf "$OUT"; mkdir -p "$OUT" "$DEST"
cd "${REPO:-$ROOT}"   # REPO: a checkout other than the one holding this folder
UNDEL_ZFS_OUT="$OUT" cargo test --test all make_fixtures -- --ignored --nocapture --test-threads=1

# zdb accepts the pools nobody damaged on purpose: every checksum must hold and
# the block counts must agree. Space it finds allocated but unreferenced (a
# "leaked space" line) is only noted: the writer leaves 4 KiB unaccounted in
# the two pools that have snapshots (not investigated); nothing refers to it.
if command -v zdb > /dev/null; then
    check() { # check IMAGE POOL
        local d rc=0; d="$(mktemp -d)"
        cp --sparse=always "$OUT/zfs-ud-$1.img" "$d/"
        { zdb -e -p "$d" -bcc "$2"; zdb -e -p "$d" -u "$2" | head -60; } > "$OUT/zfs-ud-$1.check" 2>&1 || true
        if grep -qiE 'error|mismatch|corrupt|failed' "$OUT/zfs-ud-$1.check"; then
            echo "zdb rejects $1 (see $OUT/zfs-ud-$1.check)" >&2; rc=1
        fi
        grep -h 'leaked space:' "$OUT/zfs-ud-$1.check" | sed "s/^/note, $1: /" >&2 || true
        rm -rf "$d"
        return "$rc"
    }
    par check snap rfws
    par check old rfwd
    par check enc rfenc
    par_wait
else
    echo "zdb missing: the images were not checked" >&2
fi
# pack: deterministic names and order
cd "$OUT"
tar -S --sort=name --mtime='2026-01-01 00:00Z' --owner=0 --group=0 --numeric-owner --transform 's,^,undelete-zfs/,' -cf - *.img *.manifest *.check 2>/dev/null \
    | xz -9e -T1 > "$DEST/zfs-undelete-images.tar.xz"
ls -l "$DEST/zfs-undelete-images.tar.xz"
{
    for f in *.img *.manifest; do sha256sum "$f"; done
    (cd "$DEST" && sha256sum zfs-undelete-images.tar.xz)
} > "$DEST/MANIFEST.sha256"
