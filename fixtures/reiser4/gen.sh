#!/usr/bin/env bash
# Builds target/images/reiser4/reiser4-images.tar.xz (reiser4-a/b .img/.manifest/.dirs/.links).
# The volumes are written by the real Reiser4 kernel driver, so the script builds a
# small Linux 5.16.20 kernel with the stable reiser4-for-5.16 patch built in (plus 9p,
# virtio and loop), boots it in qemu (TCG, no KVM) with the host root shared over 9p
# (initrd = busybox that mounts the share and chroots into it), and runs
# tools/make_reiser4_linux.sh in the guest with the host's reiser4progs 1.2.2.
# Judge: fsck.reiser4 -yf on each image (run inside tools/make_reiser4_linux.sh and again
# here on the host); both must print "FS is consistent."
# Needs: gcc make bc flex bison libelf-dev libssl-dev cpio qemu-system-x86 busybox-static
#        reiser4progs python3 curl xz-utils.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
WORK="${R4_WORK:-$ROOT/.base-work/reiser4}"; mkdir -p "$WORK"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/reiser4"; mkdir -p "$DEST"
source "$ROOT/tools/par.sh"
cd "$WORK"
KV=5.16.20
# download to a temporary name: an interrupted download must not be reused
get() { [ -f "$1" ] || { curl -fL -o "$1.tmp" "$2" && mv "$1.tmp" "$1"; }; }
par get linux-$KV.tar.xz https://cdn.kernel.org/pub/linux/kernel/v5.x/linux-$KV.tar.xz
# NOT the v5-unstable (Reiser5, on-disk 4.0.3) patch: reiser4progs 1.2.2 cannot check that.
par get reiser4-for-5.16.patch.gz \
  "https://sourceforge.net/projects/reiser4/files/reiser4-for-linux-5.x/reiser4-for-5.16.patch.gz/download"
par_wait
if [ ! -f bzImage ]; then
  rm -rf linux-$KV; tar xf linux-$KV.tar.xz; cd linux-$KV
  zcat ../reiser4-for-5.16.patch.gz | patch -p1 -s
  make defconfig >/dev/null
  ./scripts/config -e REISER4_FS -e INET -e NET_9P -e NET_9P_VIRTIO -e 9P_FS -e VIRTIO_PCI -e BLK_DEV_LOOP \
    -e DEVTMPFS -e TMPFS -e SERIAL_8250_CONSOLE -e BLK_DEV_INITRD -e EXT4_FS \
    -d DEBUG_INFO -d DEBUG_INFO_BTF -d MODULES -d DRM -d SOUND -d WLAN -d USB_SUPPORT -d BT -d MEDIA_SUPPORT \
    -d NETFILTER -d SECURITY -d KVM_GUEST -d XEN -d KVM -d SCSI -d ATA -d NVME_CORE -d INPUT -d RTC_CLASS -d HID \
    -d NFS_FS -d BTRFS_FS -d XFS_FS
  make olddefconfig >/dev/null
  make -j"$(nproc)" bzImage >/dev/null
  cp arch/x86/boot/bzImage ..; cd ..
fi
# initrd: busybox + init that mounts the host root (9p tag "host") and chroots into it
rm -rf ir; mkdir -p ir/bin ir/dev ir/proc ir/sys ir/new
cp "$(command -v busybox)" ir/bin/busybox
cat > ir/init <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
mount -t 9p -o trans=virtio,version=9p2000.L,msize=524288 host /new || { echo MOUNTFAIL; poweroff -f; }
RC=$(sed -n 's/.*runcmd=\([^ ]*\).*/\1/p' /proc/cmdline)
mount --bind /proc /new/proc; mount --bind /sys /new/sys; mount --bind /dev /new/dev
chroot /new /bin/sh -c "$RC"
poweroff -f
INIT
chmod +x ir/init; (cd ir && find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd.gz)
# the guest job: run the generator, then power off (init does it when the job ends)
cat > job.sh <<JOB
#!/bin/sh
sh $ROOT/tools/make_reiser4_linux.sh > $WORK/guest.log 2>&1
JOB
chmod +x job.sh
rm -rf /tmp/reiser4out
qemu-system-x86_64 -m 2048 -smp 2 -nographic -no-reboot -kernel bzImage -initrd initrd.gz \
  -virtfs local,path=/,mount_tag=host,security_model=passthrough,id=host,multidevs=remap \
  -append "console=ttyS0 quiet panic=-1 runcmd=$WORK/job.sh" >/dev/null
OUT=/tmp/reiser4out
# judge again on the host
judge() {
  cp --sparse=always $OUT/reiser4-$1.img "$WORK/j-$1.img"
  fsck.reiser4 -yf "$WORK/j-$1.img" 2>&1 | grep "FS is consistent" >/dev/null || { echo "fsck.reiser4 failed on $1"; exit 1; }
  rm -f "$WORK/j-$1.img"
}
for n in a b; do par judge "$n"; done
par_wait
rm -rf "$WORK/pack"; mkdir -p "$WORK/pack"; cp --sparse=always $OUT/reiser4-[ab].{img,manifest,dirs,links} "$WORK/pack/"
(cd "$WORK/pack" && tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - \
  reiser4-a.{img,manifest,dirs,links} reiser4-b.{img,manifest,dirs,links} | xz -9e > "$DEST/reiser4-images.tar.xz")
(cd "$WORK/pack" && sha256sum reiser4-[ab].* ; cd "$DEST" && sha256sum reiser4-images.tar.xz) > "$DEST/MANIFEST.sha256"
