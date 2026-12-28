#!/usr/bin/env bash
# Fetches the NetBSD 10.2 amd64 live image from a mirror or cdn.netbsd.org, checks its MD5
# and patches the boot.cfg inside it so the boot loader and the kernel use the
# serial console (same file length, so nothing else in the image moves).
# Used by tools/nbsd_job.py (the NetBSD VM that makes and judges the UFS fixtures).
# Usage: tools/nbsd_prep_live.sh [dir]   -> dir/live.img (default $RAWFS_WORK/nbsdvm)
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail
D="${1:-$RAWFS_WORK/nbsdvm}"
mkdir -p "$D/dl"
U=https://cdn.netbsd.org/pub/NetBSD/images/10.2
# A large file, and the main server sometimes stops half way: up to 10 tries,
# taking a mirror and the main server in turns, each continuing where the last
# one stopped. A try that stalls for a minute is given up. The file gets its
# name only when it is whole. The MD5 is the one the main server publishes,
# written here so that nothing else has to be fetched.
F=NetBSD-10.2-amd64-live.img.gz
M=https://ftp.fau.de/netbsd/images/10.2
get() { curl -sSf --connect-timeout 30 --speed-limit 10000 --speed-time 60 "$@"; }
if [ ! -f "$D/dl/$F" ]; then
    for i in 1 2 3 4 5 6 7 8 9 10; do
        if [ $((i % 2)) = 1 ]; then from=$M; else from=$U; fi
        get -C - -o "$D/dl/$F.part" "$from/$F" && { mv "$D/dl/$F.part" "$D/dl/$F"; break; }
        echo "download of $F from $from failed (try $i of 10)" >&2
        sleep 10
    done
    [ -f "$D/dl/$F" ] || { echo "could not download $F" >&2; exit 1; }
fi
want=7f6d7356aa9ffc31e21e98167ae5d4fa
got=$(md5sum "$D/dl/NetBSD-10.2-amd64-live.img.gz" | cut -d' ' -f1)
[ "$want" = "$got" ] || { echo "MD5 mismatch: $want vs $got"; rm -f "$D/dl/$F"; exit 1; }
gunzip -c "$D/dl/NetBSD-10.2-amd64-live.img.gz" > "$D/live.img"
python3 -I - "$D/live.img" <<'PY'
import sys
f = open(sys.argv[1], "r+b")
old = b"menu=Boot normally:rndseed /var/db/entropy-file;boot\n"
f.seek(0); blob = f.read()
off = blob.index(old)
f.seek(off); b = f.read(400)
end = b.index(b"clear=1\n") + len(b"clear=1\n")
cur = b[:end]
new = b"menu=Boot normally:consdev com0;boot\ndefault=1\ntimeout=1\nclear=0\n"
new = b"#" + b"-" * (len(cur) - len(new) - 2) + b"\n" + new
assert len(new) == len(cur)
f.seek(off); f.write(new)
print("boot.cfg patched at", off)
PY
echo "$D/live.img"
