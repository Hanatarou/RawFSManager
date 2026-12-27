#!/bin/bash
# pack_fixture.sh WORKDIR FAMILY TARBALL REL...  — packs the files REL (paths under
# WORKDIR, as the tests expect them under fixtures/) into OUT/FAMILY/TARBALL
# (deterministic tar.xz) and writes OUT/FAMILY/MANIFEST.sha256 (sha256 of every
# packed file and of the tarball), starting from the manifest already there, or
# else the one in fixtures/FAMILY. OUT is $RAWFS_FIXTURES_OUT (default
# target/images); fixtures/ is never written.
# small enough to store (default -1, fast).
set -e
W=$1; F=$2; T=$3; shift 3
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
D="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}/$F")"
case "$D/" in "$(realpath -m "$ROOT/fixtures")/"*) echo "refusing to write under fixtures/: $D" >&2; exit 1;; esac
mkdir -p "$D"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$W" -cf - "$@" | xz -9e -T1 > "$D/$T"
M="$D/MANIFEST.sha256"
OLD="$M"; [ -f "$OLD" ] || OLD="$ROOT/fixtures/$F/MANIFEST.sha256"
[ -f "$OLD" ] || OLD=/dev/null
# drop the stale lines of the tarball and of the same files
{ printf '%s\n' "$T"; for f in "$@"; do basename "$f"; done; } |
  awk 'FILENAME == "-" { drop[$0] = 1; next } !(substr($0, 67) in drop)' - "$OLD" > "$M.new"
( cd "$W" && sha256sum "$@" | sed 's#  .*/#  #' ) >> "$M.new"
( cd "$D" && sha256sum "$T" ) >> "$M.new"
mv "$M.new" "$M"
ls -l "$D/$T"
