#!/bin/bash
# Builds the Linux 6.19 judge VM from nothing: downloads the Ubuntu mainline
# kernel, makes a small initrd that shares the host root over 9p, and copies the
# VM scripts next to it.
#
#   bash tools/vm2/setup.sh [DIR]     (default: $RAWFS_WORK/vm2, else .base-work/vm2)
#
# Needs: qemu-system-x86, busybox-static, cpio, zstd, kmod, curl, dpkg-deb, and
# for the APFS driver gcc-14, make, git and libelf-dev.
# Run as root (the VM writes to the shared files). Then: DIR/vmq.sh SCRIPT
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(cd "$HERE/../.." && pwd)/.base-work}"
D="$(realpath -m "${1:-$RAWFS_WORK/vm2}")"
# VM_KERNEL=5.15.150 (with VM_RELEASE=5.15.150-0515150-generic) makes the older
# VM some image recipes need (classic HFS, ReiserFS)
VER=${VM_KERNEL:-6.19.14}
KV=${VM_RELEASE:-6.19.14-061914-generic}
URL=https://kernel.ubuntu.com/mainline/v$VER/amd64
APFS_RW=9b5630a00531b96db73a3fee9dcae1011ed24ff6
for t in qemu-system-x86_64 busybox cpio zstd depmod modprobe curl dpkg-deb; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 1; }
done
mkdir -p "$D/dl"

# ---- the kernel and its modules, checked against the published SHA-256 -------
curl -sSfL -o "$D/dl/CHECKSUMS" "$URL/CHECKSUMS"
grep -E "^[0-9a-f]{64}  linux-(image-unsigned|modules)-$KV" "$D/dl/CHECKSUMS" > "$D/dl/SHA256SUMS"
[ "$(wc -l < "$D/dl/SHA256SUMS")" = 2 ] || { echo "unexpected CHECKSUMS of $URL" >&2; exit 1; }
rm -rf "$D/x"; mkdir -p "$D/x"
while read -r _ name; do
  [ -f "$D/dl/$name" ] || curl -sSfL -o "$D/dl/$name" "$URL/$name"
done < "$D/dl/SHA256SUMS"
(cd "$D/dl" && sha256sum -c --quiet SHA256SUMS)
while read -r _ name; do dpkg-deb -x "$D/dl/$name" "$D/x"; done < "$D/dl/SHA256SUMS"
# guest_prep.sh looks under x/usr/lib/modules
if [ ! -d "$D/x/usr/lib/modules" ]; then mkdir -p "$D/x/usr/lib"; mv "$D/x/lib/modules" "$D/x/usr/lib/"; fi
# ---- the APFS driver (linux-apfs-rw), built for this kernel --------------------
if [ "$VER" != 6.19.14 ]; then :
elif command -v gcc-14 >/dev/null; then
  grep -E "^[0-9a-f]{64}  linux-headers-$VER-" "$D/dl/CHECKSUMS" > "$D/dl/HEADERS"
  while read -r _ name; do
    [ -f "$D/dl/$name" ] || curl -sSfL -o "$D/dl/$name" "$URL/$name"
  done < "$D/dl/HEADERS"
  (cd "$D/dl" && sha256sum -c --quiet HEADERS)
  while read -r _ name; do dpkg-deb -x "$D/dl/$name" "$D/x"; done < "$D/dl/HEADERS"
  A="$D/apfs-rw"; rm -rf "$A"; git init -q "$A"
  git -C "$A" fetch -q --depth 1 https://github.com/linux-apfs/linux-apfs-rw "$APFS_RW"
  git -C "$A" checkout -q FETCH_HEAD
  make -s -C "$A" KERNEL_DIR="$D/x/usr/src/linux-headers-$KV" KERNELRELEASE="$KV" CC=gcc-14 HOSTCC=gcc-14 -j"$(nproc)"
  install -D -m 644 "$A/apfs.ko" "$D/x/usr/lib/modules/$KV/extra/apfs.ko"
else
  echo "gcc-14 not found: the VM will have no APFS driver (judge_apfs.sh will fail)" >&2
fi
depmod -b "$D/x/usr" "$KV"

# ---- initrd: busybox plus the 9p modules --------------------------------------
I="$D/initrd"; rm -rf "$I"; mkdir -p "$I/bin" "$I/mods" "$I/proc" "$I/sys" "$I/dev" "$I/root"
cp "$(command -v busybox)" "$I/bin/busybox"
ln -s busybox "$I/bin/sh"
: > "$I/mods/order"
for m in virtio_pci 9pnet_virtio 9p; do
  modprobe -d "$D/x/usr" -S "$KV" --show-depends "$m" | while read -r how path _; do
    [ "$how" = insmod ] || continue
    n="$(basename "$path")"; n="${n%.zst}"
    grep -qx "$n" "$I/mods/order" && continue
    case "$path" in *.zst) zstd -dqf "$path" -o "$I/mods/$n";; *) cp "$path" "$I/mods/$n";; esac
    echo "$n" >> "$I/mods/order"
  done
done
cat > "$I/init" <<'INIT'
#!/bin/sh
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sys /sys
/bin/busybox mount -t devtmpfs dev /dev
while read -r m; do /bin/busybox insmod /mods/$m; done < /mods/order
/bin/busybox mount -t 9p -o trans=virtio,version=9p2000.L,msize=524288,cache=mmap host /root
for d in proc sys dev; do /bin/busybox mount --move /$d /root/$d; done
/bin/busybox mkdir -p /root/dev/pts /root/dev/shm
# kernel threads (ZFS opens its disks from them) look for /dev out here
/bin/busybox mount -t devtmpfs dev /dev
/bin/busybox mount -t devpts devpts /root/dev/pts
/bin/busybox mount -t tmpfs shm /root/dev/shm
/bin/busybox mount -t tmpfs run /root/run
run=$(/bin/busybox sed -n 's/.*runcmd=\([^ ]*\).*/\1/p' /root/proc/cmdline)
/bin/busybox chroot /root /usr/bin/env -i HOME=/root \
  PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin /bin/sh "$run"
/bin/busybox poweroff -f
INIT
chmod +x "$I/init"
(cd "$I" && find . | cpio -o -H newc --quiet | gzip -9) > "$D/initrd.gz"

cp "$HERE"/guest_prep.sh "$HERE"/guest_serve.sh "$HERE"/vmq.sh "$HERE"/vmserve.sh "$D/"
chmod +x "$D"/*.sh
echo "$KV" > "$D/kv"
rm -f "$D/.depmod-done"
echo "VM ready in $D"
