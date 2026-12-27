# Judge VM: Linux 6.19 (Ubuntu mainline)

The image scripts run inside this VM when they need a real kernel driver. It
boots a mainline 6.19 kernel (XFS realtime, f2fs, btrfs and xfs as modules);
the host root is shared over 9p and a tiny initrd chroots into it, so the guest
uses the tools installed on the host.

Set-up, on an x86-64 Linux, as root:

    apt-get install qemu-system-x86 busybox-static cpio zstd kmod curl
    bash tools/vm2/setup.sh

`setup.sh` downloads the kernel from kernel.ubuntu.com, checks its SHA-256,
builds the initrd and puts everything in `$RAWFS_WORK/vm2` (`$RAWFS_WORK` is a
folder of your choice; it defaults to `.base-work` in the project). The first
job starts the VM; jobs go through `$RAWFS_WORK/vm2/vmq.sh SCRIPT`. To turn it
off: `touch $RAWFS_WORK/vm2/q/STOP`. It runs without KVM, so it is slow.

The tools a script needs (for example `hfsprogs`) are installed on the host.

Notes: the guest sees the host's `/var/tmp` (9p); put loop images on a tmpfs
inside the guest. xfsprogs >= 6.14 (built from git.kernel.org, tests only) is
needed for realtime groups. The kernel prints a harmless "Bad page state" oops
once while XFS clears stale log blocks on the first mount.
