# UFS test images

Test volumes for the UFS1 / UFS2 engine. They are made **once**, inside a
FreeBSD VM with the native `newfs`, kernel and tools, and stored here as a
`.tar.xz`. Tests and manual checks only unpack them; nothing in the test suite
creates an image.

| File | What it is |
|---|---|
| `ufs-images.tar.xz` | FreeBSD-made images below and their manifests (1.8 MB packed). It unpacks into a `ufs/` folder. |
| `ufs-images-freebsd.tar.xz` | FreeBSD-made: `acl-ref`, `gjc`, `gjl`, `nfs4` (+ its log). |
| `ufs-images-netbsd.tar.xz` | NetBSD-made: `ufsold`, `wapbl`, `wapbl_dirty` (+ newfs/fsck/manifest sidecars) and the makefs image `ufs42` with its `ufs42.sha`. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How the images were made (FreeBSD VM). Run it only to rebuild the base on purpose. |

## Images

Each image is gzip-compressed inside the tarball (`name.img.gz`); `gen.sh` makes
them and `gen-bsdlabel.sh` makes the two disk images with a BSD label.

| Image | Layout |
|---|---|
| `u1`, `u1su`, `u1b4k` | UFS1 (`-O1`), 96 MiB, full test tree; plain, with soft updates, 4 KiB blocks. |
| `u2`, `u2su`, `u2j`, `u2gj`, `u2b4k`, `u2b64k`, `u2f1` | UFS2, 96 MiB (64 or 128 for some), full test tree: plain, soft updates, SU journal, gjournal, 4 KiB and 64 KiB blocks, 8 KiB fragments. |
| `e1`, `e1b4k`, `e1tiny`, `e2`, `e2su`, `e2b4k`, `e2b64k`, `e2j`, `e2tiny` | Empty volumes for the writer (4 to 64 MiB). |
| `acl-ref` | UFS2 volume made by the FreeBSD 15.1 kernel with POSIX.1e ACLs on (`tunefs -a`): files `f`, `g` and folder `d` carry ACLs set with `setfacl`. The reference for the `posix1e.acl_*` attribute bytes (`tools/make_ufs_acl_freebsd.sh`). |
| `mk1le`, `mk1be`, `mk2le`, `mk2be` | `makefs` images, native and **big-endian**. The engine reads and writes the big-endian ones (the writer tests normalize makefs's cluster sums, which it leaves in host order). |
| `dirty` | A UFS2 volume copied while still mounted (not clean). The engine refuses to write to it. |
| `snap` | A UFS2 volume with a snapshot (`mksnap_ffs`). |
| `ufs-bsdlabel-whole` | BSD label on the whole disk: a (UFS), b (swap), d (UFS). Manifests `.a` and `.d`. |
| `ufs-mbr-bsdlabel` | MBR with one FreeBSD slice (0xA5) holding that label. |

`u1.manifest` and `u2.manifest` list what FreeBSD saw, one line per object:
`T|path|mode|uid|gid|flags|size|nlink|ino|sha256|link`, and one line per extended
attribute: `X|path|namespace|name|hex value`. `mk.manifest` is the same for the
`makefs` images. `u1.fsck` and `u2.fsck` are the `fsck_ffs -n` output after unmount.

## What is inside the full test tree

- `files/` of 0 to 1,048,579 bytes around every block and fragment edge, and a 5.3 MB `large`.
- `sparse/` with holes at the start, in the middle and past the double-indirect range, including a 3 GB sparse file.
- `links/` fast and slow symbolic links (lengths 59/60/119/120), hard links and a FIFO.
- `big/` a directory of 1500 long names, then 300 removed.
- `deep/`, Unicode and 255-character names, extended attributes, file flags and permission corner cases.

Content is deterministic: numbered text lines, different in every block, so it
compresses well.

## Checking by hand on Windows

1. Unpack: `tar -xJf ufs-images.tar.xz`, then gunzip the image you want (`.img.gz`).
2. Open the `.img` in RawFSManager. It should be detected as UFS1 or UFS2.
3. Compare the listing with the manifest and extract a few files.
4. For a write check, work on a copy, then run `fsck_ffs -n` on it from FreeBSD.

## gjournal and NFSv4 ACL images
- `gjc.img.gz`: UFS2 on a gjournal provider (512 MiB, 128 MiB journal at the end, journal empty: metadata flags CLEAN). `gjl.img.gz`: the same volume copied while mounted with writes in flight (journal not empty). Made by `tools/make_ufs_gjournal_freebsd.sh` on FreeBSD 15.1.
- `nfs4.img.gz`: UFS2 with NFSv4 ACLs (`tunefs -N enable`), objects with and without ACLs and a folder with inheritable entries; `nfs4.freebsd-log.txt` is what FreeBSD showed (getfacl, raw `system:nfs4.acl`). Made by `tools/make_ufs_nfs4_freebsd.sh`.

## NetBSD images (`ufs-images-netbsd.tar.xz`)

| Image | What it is | Made by / judged by |
|---|---|---|
| `ufsold` | UFS1 in the 4.3BSD format (`newfs -O`, 4.2BSD inodes, `fs_old_flags` without `FS_FLAGS_UPDATED`) with rotational tables: 24 MiB, 12 groups of 16 cylinders, 8 rotational positions, interleave 2, track skew 3. Test: `ufs_oldfs.rs`. Sidecars `ufsold.newfs`, `ufsold.fsck`, `ufsold.ls`. | NetBSD **1.6.2** i386 (newfs, kernel, fsck_ffs): NetBSD 2.0 and later always write one cylinder per group and no tables, so no newer newfs can make it. `tools/make_ufs_old_netbsd.sh`. |
| `wapbl` | UFS2 with a WAPBL log inside the file system (created by the first `mount -o log`), cleanly unmounted: the log is empty. 64 MiB, `wapbl.manifest`, `wapbl.fsck`, `wapbl.dumpfs`. | NetBSD 10.2 amd64, `tools/make_ufs_wapbl_netbsd.sh`. |
| `wapbl_dirty` | Same layout; the VM was killed by qemu in the middle of a burst of creates, renames and removes: a real crash image, `fs_clean` 2, committed log to replay. `wapbl_dirty.fsck` shows `fsck_ffs -n` saying "replaying journal". | same |
| `ufs42` | 4.2BSD UFS made by NetBSD `makefs` (see `tools/judge_ufs42.sh`); `ufs42.sha` lists its files. | |

All data are deterministic (`tools/base/data.py` `blob`), the volumes are not.

### The NetBSD judge (`RAWFS_NBSD_FSCK`)
Tests that mention `RAWFS_NBSD_FSCK` run the program it names as `fsck_ffs -n -f IMAGE` (or `-y` to salvage makefs images) and need exit status 0. Without it they skip, and fail under `RAWFS_REQUIRE_TOOLS=1`.
- **Linux build (what the variable points to).** `tools/judge_ufs42.sh [workdir]` sparse-clones the NetBSD sources from GitHub and builds NetBSD's own `fsck_ffs` for Linux, including `sys/kern/vfs_wapbl.c` in its userland mode, so a WAPBL log is detected and checked. Then `export RAWFS_NBSD_FSCK=<workdir>/fsck_ffs` (default `/tmp/ufs42-judge/fsck_ffs`). `tools/judge_ufs_old.sh` and `tools/judge_ufs_wapbl.sh` reuse that build. It agrees with the real thing on all the images here (checked: clean, `ufsold`, `wapbl`, `wapbl_dirty`).
- **Real NetBSD VM.** `tools/nbsd_prep_live.sh` fetches the NetBSD 10.2 amd64 live image (boot.cfg patched to the serial console); `tools/nbsd_judge.sh image.img[.gz] [image2]` boots it under `qemu-system-x86_64` (TCG, no KVM; about 4 minutes), runs `fsck_ffs -n -f`, mounts the volume read-only and read-write with the NetBSD kernel (a WAPBL log is replayed by the kernel) and checks again. One boot is too slow to use as `RAWFS_NBSD_FSCK` for every test call, so it judges the stored fixtures and engine-written images in batches. `tools/nbsd_job.py` is the job runner behind it (and behind the WAPBL fixtures); `tools/nbsd162_job.py` boots the NetBSD 1.6.2 install floppies (`tools/nbsd162_prep.sh`).
- Snapshots (`snap`) were made by FreeBSD `mksnap_ffs` and are judged by `tools/judge_ufs_snap.sh` (FreeBSD VM); the image is in `ufs-images.tar.xz`.

## NetBSD small-log images (`ufs-images-netbsd-small.tar.xz`)

| Image | What it is | Made by / judged by |
|---|---|---|
| `wapbl_small` | UFS2, 64 MiB, WAPBL log of **64 KiB** inside the file system (`tunefs -l 65536` before the first `mount -o log`; dumpfs: `loc1 128` sectors of `loc2 512` bytes, log inode 3), cleanly unmounted. 64 KiB is the smallest log the NetBSD kernel mounts (`wapbl_start` refuses `count * blksize < MAXPHYS`). Sidecars `.dumpfs`, `.dumpfs2`, `.fsck`, `.manifest`, `.tunefs`. | NetBSD 10.2 amd64 VM, `tools/make_ufs_wapbl_small_netbsd.sh`; NetBSD `fsck_ffs -n -f` clean (exit 0, Phase 5), kernel mount ro and rw, fsck again clean (`.nbsd-judge`); Linux build of fsck_ffs clean. |
| `wapbl_small_dirty` | Same layout; the VM was killed by qemu during a burst of creates, renames and removes, after a file was deleted while still open (the log holds committed transactions and the unlinked inode). Before replay `fsck_ffs -n` can only report that inode as `UNREF FILE I=11678` ("CANNOT REPLAY JOURNAL IN -n MODE"); after the NetBSD kernel replays the log at `mount -o log` (inode freed) `fsck_ffs -n -f` is clean, 198 files (`.nbsd-judge`). The Linux fsck_ffs `-y` replays the log but only clears the orphan itself. | same |
