#!/bin/sh
D="$(cd "$(dirname "$0")" && pwd)"
KV=$(cat "$D/kv" 2>/dev/null || echo 6.19.14-061914-generic)
mkdir -p /lib/modules; # a link left by a VM of another folder is pointed here again
[ -e /lib/modules/$KV ] && [ ! -L /lib/modules/$KV ] || ln -sfn $D/x/usr/lib/modules/$KV /lib/modules/$KV
[ -f $D/.depmod-done ] || { depmod $KV && touch $D/.depmod-done; }
for m in loop nls_utf8 xfs btrfs f2fs apfs zfs hfs hfsplus ext4 md_mod linear raid0 raid1 raid10 raid456 dm_raid dm_integrity dm_thin_pool dm_snapshot dm_cache dm_writecache dm_crypt null_blk; do modprobe -S $KV $m 2>&1 | head -2; done
echo "=== GUEST READY ==="
[ -n "$1" ] && { sh "$1"; echo "=== GUEST EXIT $? ==="; }
