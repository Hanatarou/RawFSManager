#!/bin/bash
# Run in the Linux VM: a v1 policy made by e4crypt from a passphrase.
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"   # VM jobs are started with sh
set -x
HERE="$(cd "$(dirname "$0")" && pwd -P)"; ROOT="$(dirname "$HERE")"
# New images never go to fixtures/ (the stored ones): see RAWFS_FIXTURES_OUT.
NEW=$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")
O=$(realpath -m "$NEW/crypt")
case "$O/" in "$ROOT/fixtures/"*) echo "refusing to write under fixtures/: $O" >&2; exit 1;; esac
mkdir -p "$O"
# The images are built on a tmpfs (the VM root is a 9p share) and copied sparse.
W=$(mktemp -d /tmp/cpw.XXXXXX); mount -t tmpfs -o size=64m tmpfs $W
I=$W/ext4-crypt-pw.img; M=/tmp/cpw-mnt; mkdir -p $M
rm -f $O/ext4-crypt-pw.img; truncate -s 16M $I; mkfs.ext4 -q -F -O encrypt -b 4096 $I
mount -o loop $I $M
mkdir $M/secret
OUT=$(echo "correct horse battery" | e4crypt add_key -q $M 2>&1); echo "$OUT"
DESC=$(echo "$OUT" | grep -o '\[[0-9a-f]*\]' | tr -d '[]' | head -1)
[ -z "$DESC" ] && DESC=$(e4crypt get_policy $M 2>/dev/null)
e4crypt set_policy $DESC $M/secret
echo "policy desc $DESC"
printf 'passphrase file\n' > $M/secret/note.txt
mkdir $M/secret/sub; printf 'inner\n' > $M/secret/sub/in.txt
sync
python3 - <<PY
import hashlib
print("sha", hashlib.sha256(b"passphrase file\n").hexdigest())
PY
umount $M
cp --sparse=always $I $O/; umount $W; rmdir $W
echo "$DESC" > $O/ext4-crypt-pw.desc
