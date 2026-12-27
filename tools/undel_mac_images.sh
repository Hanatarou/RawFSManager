#!/usr/bin/env bash
# Gets the APFS and HFS+ volumes with deleted files that real macOS made
# (tools/undel_make_mac.sh, run on a GitHub macOS runner by
# .github/workflows/macos.yml of this project), and cuts the volume out of each disk
# image (one GPT partition). Needs gh (logged in) and python3.
#
#   tools/undel_mac_images.sh OUTDIR     -> OUTDIR/<name>.img and <name>.manifest
#   SCRIPT=undel_make_mac.sh (default): apfs-clean apfs-fill hfsj-clean hfsj-fill hfs-clean hfsx-clean
#   SCRIPT=undel_make_mac2.sh: hfsj-ovf hfsj-attr apfs-fq0 apfs-fq1 apfs-fq3 apfs-fqw
# OUTDIR may not be under fixtures/. The images are unpacked side by side.
# Set RUN=<run id> to take an earlier run instead of starting a new one.
# Set MAC_DIR=<dir> to take what a macOS job left in <dir>/<script name>/
# (images.yml does): no gh and no repository are needed then.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="$(realpath -m "$1")"
case "$OUT/" in "$(realpath -m "$HERE/../fixtures")/"*) echo "refusing to write under fixtures/: $OUT" >&2; exit 1;; esac
mkdir -p "$OUT"
SCRIPT="${SCRIPT:-undel_make_mac.sh}"
W="$(mktemp -d)"
trap 'rm -rf "$W"' EXIT
if [ -n "${MAC_DIR:-}" ]; then
    mkdir -p "$W/mac-out"
    cp -r "$MAC_DIR/${SCRIPT%.sh}/." "$W/mac-out/"
else
# The GitHub repository of this checkout, on the branch REF (default main).
REPO="${REPO:-$(cd "$(dirname "$0")" && gh repo view --json nameWithOwner -q .nameWithOwner)}"
REF="${REF:-main}"
RUN="${RUN:-}"
if [ -z "$RUN" ]; then
    latest() { gh api "repos/$REPO/actions/workflows/macos.yml/runs?per_page=1&event=workflow_dispatch" --jq '.workflow_runs[0].id // 0'; }
    before=$(latest)
    gh api -X POST "repos/$REPO/actions/workflows/macos.yml/dispatches" -f ref="$REF" -f "inputs[script]=tools/$SCRIPT"
    # until the new run is listed
    for _ in $(seq 60); do sleep 2; RUN=$(latest); [ "$RUN" != "$before" ] && break; done
    [ "$RUN" != "$before" ] || { echo "the dispatched run did not appear"; exit 1; }
fi
while [ "$(gh api "repos/$REPO/actions/runs/$RUN" --jq .status)" != completed ]; do sleep 10; done
gh run download "$RUN" -R "$REPO" -D "$W"
fi
unpack() { # unpack FILE.raw.gz
    local n; n="$(basename "$1" .raw.gz)"
    gzip -dc "$1" | dd of="$W/$n.disk" bs=1M iflag=fullblock conv=sparse status=none
    python3 -I - "$W/$n.disk" "$OUT/$n.img" <<'PY'
import struct, sys
src, dst = sys.argv[1:3]
f = open(src, "rb")
f.seek(512)
h = f.read(92)
lba, n, sz = struct.unpack("<Q", h[72:80])[0], struct.unpack("<I", h[80:84])[0], struct.unpack("<I", h[84:88])[0]
f.seek(lba * 512)
first, last = struct.unpack("<QQ", f.read(sz)[32:48])
f.seek(first * 512)
left, zero = (last - first + 1) * 512, bytes(1 << 20)
with open(dst, "wb") as out:  # zeros become holes
    while left:
        piece = f.read(min(left, len(zero)))
        if not piece:
            break
        left -= len(piece)
        if piece == zero:
            out.seek(len(piece), 1)
        else:
            out.write(piece)
    out.truncate()
PY
    cp "$W/mac-out/$n.manifest" "$W/mac-out/$n.verify" "$OUT/"
}
. "$HERE/par.sh"
for f in "$W"/mac-out/*.raw.gz; do par unpack "$f"; done
par_wait
