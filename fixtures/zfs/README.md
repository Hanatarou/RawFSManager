# ZFS test images

Test pools for the ZFS engine. They are made **once** and stored here as a
`.tar.xz`. Tests and manual checks only unpack them; nothing in the test suite
creates an image.

| File | What it is |
|---|---|
| `zfs-images.tar.xz` | The five images and the manifests below (737 MB unpacked, about 10.7 MB packed). |
| `zfs-images-quota.tar.xz` | `zfs-w-quota.img` (pool `rfwq`: quota, refquota, reservation, refreservation, nested reservations, a snapshot, clones with a live list, POSIX ACLs) and `zfs-w-clone.img` (pool `rfwc`, `livelist` off: clones, snapshots of clones, a clone with reservation and quota), with the properties the kernel reports. Made by `tools/make_zfs_quota_linux.sh` and `make_zfs_clone_linux.sh`. |
| `MANIFEST.sha256` | SHA-256 of every image, manifest and the tarball. |
| `gen.sh` | How the images were made (OpenZFS in a Linux VM). Run it only to rebuild the base on purpose. |

## Images

| Image | Size | Pool | What it is |
|---|---|---|---|
| `zfs-basic.img` | 320 MiB | `rfbasic` | Every ZPL layout: system attributes, fat and micro ZAP, holes, embedded blocks, gang blocks, spill blocks, links, extended attributes. Child datasets (record sizes 512, 4K, 1M; `xattr=dir`; `dnodesize=auto`), a snapshot, a deduplicated dataset and a passphrase-encrypted dataset. |
| `zfs-raidz1-0.img`, `-1`, `-2` | 96 MiB each | `rfraidz1` | One RAID-Z1 pool over three disks (ashift 9). Open all three together. |
| `zfs-w-snap.img` | 128 MiB | `rfws` | Write target: a snapshot with a file written before it and one after. |

`basic*.manifest` and `raidz1*.manifest` list what the kernel saw in each
dataset, one line per entry: hex-encoded path, type, mode, uid, gid, size, link
count, SHA-256 (or link target) and extended-attribute hashes. The read tests
compare the engine's listing with them. The passphrase of the encrypted dataset
is `secretpass`.

## What is not here

Mirrors, RAID-Z2/Z3, the compression and checksum matrix, the pool version 28
and the FreeBSD-made pools are not part of this base. The tests that need them
skip themselves.

## Data

Files whose layout depends on being incompressible (the 700 KB `noise.bin`,
`Documentos/contrato.pdf`, `holes.bin`, `child/rs4k.bin`, `big1m/r3m.bin`) use
fixed-seed pseudo-random bytes. Everything else is deterministic and
compressible: each 4 KiB block starts with a SHA-256 of (file seed, block
number) and is filled with repeating text.

## Checking by hand on Windows

1. Unpack: `tar -xJf zfs-images.tar.xz` (the `tar.exe` that ships with Windows 10 and 11). It needs about 740 MB of free space.
2. Open `zfs-basic.img`, or the three `zfs-raidz1-*.img` files together, in RawFSManager. They should be detected as ZFS.
3. Compare the listing with the manifests and extract a few files.
4. For a write check, work on a copy, then run `zpool import -d <folder>` and `zpool scrub` on it from Linux.

## Extra images (`zfs-images-more.tar.xz`)
zfs-comp, legacy, mirror, raidz2, raidz3 and the w-* write-test pools (default, legacy, mirror, nofeat), with manifests. Made with `ZFS_SECTIONS=more tools/base/zfs_gen.sh`.

## FreeBSD images (`zfs-images-fbsd.tar.xz`)
zfs-fbsd-makefs.img (`makefs -t zfs`) and zfs-fbsd-zpool.img (`zpool create` on FreeBSD 15.1, OpenZFS 2.4.2). Made by `tools/base/zfs_gen.sh fbsd`. The FreeBSD guest has no Python, so the manifests come from the shell fallback and cover a small tree.

## Intent log images (`zfs-images-zil.tar.xz`)
zfs-zil.img: a pool (`zlp`, OpenZFS 2.2.2 on Linux 6.8) copied while live, with sync=always and the txg timer far away, so its log holds 54 records (create, mkdir, symlink, write inline and indirect, truncate, setattr, link, rename, remove, rmdir) that are in no committed group. zfs-zil.manifest is the tree after the kernel replayed the log of a second copy. Made by `tools/make_zfs_zil_linux.sh` in the Linux VM.

## Allocation class images (`zfs-images-class.tar.xz`)
zfs-cl-{0,1,2}.img: pool `rfcl` (OpenZFS 2.2.2 on Linux 6.8) with one disk, a special vdev (metadata and blocks up to 16K) and an empty dedup vdev, written by the kernel; zfs-cl.manifest is its tree. Made by `tools/make_zfs_class_linux.sh` in the Linux VM.

## Feature images (`zfs-images-feat.tar.xz`)
Pools that exercise ZFS vdev and block features, written by the kernel with OpenZFS 2.3.9 (module built against Ubuntu 6.8.0-100 headers, run in the Linux VM). Pools that need no 2.3 feature use `compatibility=openzfs-2.2` (2.2 reads them); rzx and fdt/fdtl use `openzfs-2.3`. All use ashift 12 and a mountpoint of `/tmp/feat/m`. Each manifest is the kernel's view of the tree. About 0.5 MB packed, 1.6 GB sparse unpacked (the files are sparse: use `tar -xS` or `cp --sparse=always`).

| Image(s) | Pool | What it tests |
|---|---|---|
| `zfs-draid-{0..4}.img` | `rfdr` | dRAID `draid1:2d:5c:1s` (200 MiB disks): files written, one deleted, one added. |
| `zfs-draid2-{0..6}.img` | `rfdr2` | dRAID `draid2:3d:7c:0s`, two parity, seven disks. |
| `zfs-rzx-{0..3}.img` | `rfrzx` | RAID-Z1 of three disks expanded to four (`zpool attach`): files from before (old width) and after (new width) the reflow. |
| `zfs-rm-{0,1}.img` | `rfrm` | Two disks, files on both, disk 1 removed (indirect vdev with a mapping), more files afterwards. Disk 1 may be left out. |
| `zfs-brt-0.img` | `rfbrt` | Block cloning: `clone1.bin` and `clone2.bin` are reflinks of `orig.bin` (bcloneused 48K, ratio 3.00x). |
| `zfs-dd-0.img` | `rfdd` | `dedup=sha256` with the legacy dedup table (three identical files and another). |
| `zfs-fdt-0.img` | `rffdt` | `fast_dedup`, dedup log flushed into the table (both log objects empty). |
| `zfs-fdtl-0.img` | `rffdl` | `fast_dedup` with an unflushed log (10 entries in the log, `zfs_dedup_log_txg_max` large). |
| `zfs-rb-{0,1,2}.img` | `rfrb` | Mirror whose member was replaced by a sequential rebuild (`zpool replace -s`); image 1 is the detached old disk, open 0 and 2. |
| `zfs-rd-0.img`, `zfs-rd.redacted` | `rfrd` | A received redacted snapshot `recv@S` (`zfs send --redact`): the redacted ranges of the file in `zfs-rd.redacted` (one path a line) read as zeros, because a receive stores them as holes; `zfs-rd.manifest` leaves it out. |

Judges (each image set, on a copy, before it was stored): `zdb -e -bcc` (no leaks, all checksums), import with loop devices, `zpool scrub -w` (no errors, 0B repaired) and the mounted tree equal to the manifest; the manifest must hold at least three non-empty files. Made by `tools/make_zfs_feat_linux.sh` (needs an OpenZFS 2.3 build; run with `ZFS_BUILD=<prefix>`).

## Resumable receive image (`zfs-images-resume.tar.xz`)
`zfs-w-resume.img` (256 MiB, pool `rfwr`, OpenZFS 2.3.9 on Linux 6.8) and `zfs-w-resume.props` (`receive_resume_token` of every dataset, as the kernel reports it). `rfwr/src` has snapshots `s1`, `s2`; `rfwr/done` is a finished `receive -s` of `s1` that then took an interrupted incremental `s1 -> s2` (resume fields in the hidden `%recv` child); `rfwr/full` is an interrupted full receive of `s2` (resume fields in the dataset); `rfwr/rc` is a clone of `src@s1` with snapshot `C`, and `rfwr/src#rbook` is a redaction bookmark (`zfs redact src@s1 rbook rc@C`). Made by `tools/make_zfs_resume_linux.sh`; judged by `zdb -e -bcc` (no leaks) and, on a copy, `zfs receive -A` on both interrupted datasets (tokens present before, gone after, `zdb -bcc` clean again). Used by `tests/all/zfs_resume.rs`.
