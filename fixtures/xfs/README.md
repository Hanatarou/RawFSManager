# XFS test images

Test volumes for the XFS engine. They are made **once** and stored here as a
`.tar.xz`. Tests and manual checks only unpack them; nothing in the test suite
creates an image.

| File | What it is |
|---|---|
| `xfs-images.tar.xz` | The three images and two manifests below (1.8 GB unpacked, about 2.6 MB packed). |
| `xfs-images-rt.tar.xz` | Two volumes with a realtime device (`xfs-rt-a` extent size 4k, `xfs-rt-b` 64k): `.data`, `.rt`, `.sha` (sha256 of every file) and `.info` (xfs_info). Files written by the kernel into a realtime folder and an ordinary one. Made by `tools/make_xfs_rt_linux.sh`. |
| `xfs-images-rtg.tar.xz` | Two volumes with realtime **groups** (`metadir`, `rgsize=48m`, 5 groups): `xfs-rtg-a` (reflink + rmapbt, reflinked copies in the realtime groups) and `xfs-rtg-b` (metadir only). `.data`, `.rt`, `.sha`, `.info`. Files written by the Linux 6.19 kernel (Ubuntu mainline) into a realtime folder and an ordinary one. Made by `tools/make_xfs_rtg_linux.sh` (Linux >= 6.13 with CONFIG_XFS_RT, xfsprogs >= 6.14). |
| `xfs-images-rtg.tar.xz` | Three volumes with realtime **groups** (`metadir`, `rgsize=16m`, 6 groups): `xfs-rtg-a` (reflink + rmapbt, reflinked copies in the realtime groups), `xfs-rtg-b` (metadir only) and `xfs-rtg-c` (like a, plus 60 separate shared ranges: reference-count trees with levels). `.data`, `.rt`, `.sha`, `.info`. Files written by the Linux 6.19 kernel (Ubuntu mainline) into a realtime folder and an ordinary one. Made by `tools/make_xfs_rtg_linux.sh` (Linux >= 6.13 with CONFIG_XFS_RT, xfsprogs >= 6.14). |
| `xfs-images-quota.tar.xz` | `xfs-quota-ugp.img` (320 MiB, V5): user, group and project quota accounting on, files of several users, groups (2000, 3000) and projects (42, 43) written by the kernel; `.info` is `xfs_quota report`. Made by `tools/make_xfs_quota_linux.sh`. |
| `MANIFEST.sha256` | SHA-256 of every image, manifest and the tarball. |
| `gen.sh` | How the images were made (Linux VM, `mkfs.xfs`, the kernel driver). Run it only to rebuild the base on purpose. |

## Images

| Image | Size | Layout |
|---|---|---|
| `xfs-v5.img` | 1 GiB | Default `mkfs.xfs` (V5): CRC, finobt, rmapbt, reflink, bigtime, inobtcount, sparse inodes. Every directory, file and attribute layout. |
| `xfs-v4.img` | 512 MiB | V4 (no CRC, `ftype=0`). |
| `xfs-dirty.img` | 300 MiB | Shut down with committed log transactions that were not written back. Opening it read-only must show the state before replay; a write needs recovery. |

`xfs-v5.manifest` and `xfs-v4.manifest` list what the Linux kernel saw in each
volume, one line per entry: path, type, mode, uid, gid, link count, size,
SHA-256 (or link target) and extended attributes. The read tests compare the
engine's listing with them.

## What is inside the V5 and V4 images

- `sizes/len-N` files from 1 byte to 1,000,000, `big.bin` (8 MiB), `small.txt`, an empty file and a Unicode name.
- `frag.bin` and `frag2.bin`, written in turns so their extents interleave (B-tree data fork); `sparse.bin` (80 MiB with three data islands); `unwritten.bin` (preallocated space); `holes.bin` (a hole every other block).
- `reflink-a/b/c` shared extents (V5 only).
- Hard links, short, long and maximum-length symbolic links, a FIFO and a character device.
- `dirs/` with every directory layout: short form, block, leaf, node, and two B-tree folders filled in turns; some entries removed afterwards.
- `deep/` 20 levels, and `xattr/` with attributes in every layout (short form, leaf, node, remote) and in the `user`, `trusted` and `security` namespaces.
- `small.txt` is owned by 1000:1001 with mode 0640; `hard1` is setuid; `sizes/len-1` is immutable and `sizes/len-511` is append-only.

Every file's content is deterministic: each 4 KiB block starts with a SHA-256 of
(file seed, block number) and is filled with repeating text. No two blocks are
equal, so a wrong extent or a short copy is always detected.

## Checking by hand on Windows

1. Unpack: `tar -xJf xfs-images.tar.xz` (the `tar.exe` that ships with Windows 10 and 11). It needs about 1.8 GB of free space; the images are sparse on Linux but plain files on Windows.
2. Open an image in RawFSManager. It should be detected as XFS.
3. Compare the listing with the manifest; extract a few files and compare their SHA-256.
4. For a write check, work on a copy of the image, then run `xfs_repair -n` on it from Linux.

## Extra image (`xfs-images-more.tar.xz`)
xfs-quota.img (V5, user/group/project quota), made by `tools/base/xfs_quota.sh`.

| `rtg-data.img.gz`, `rtg-rt.img.gz` | Empty volume with realtime groups (xfsprogs 6.17 `mkfs.xfs -m metadir=1,reflink=1,rmapbt=1 -r rgsize=48m`; 5 groups of 12288 blocks); `xfs_repair -n` 6.17 accepts it. No kernel here can populate it (host lacks CONFIG_XFS_RT, VM kernel 6.8 predates metadir). |

## Format variants (`xfs-images-variants.tar.xz`)

Four more images made by `gen.sh` with `MORE_ONLY=1` (the same tree and manifests as `xfs-v5`, filled by the Linux 6.8 kernel, all `xfs_repair -n` clean), read by `xfs_read_fixture_1k`, `_4kn`, `_nrext64` and `_plain` in `tests/all/xfs_read.rs`:

| Image | mkfs options |
|---|---|
| `xfs-1k.img` | `-b size=1024 -n size=8192` (1 KiB blocks, 8 KiB directory blocks) |
| `xfs-4kn.img` | `-s size=4096` (4 KiB sectors) |
| `xfs-nrext64.img` | `-i nrext64=1` (large extent counters) |
| `xfs-plain.img` | V5 without `finobt`, `rmapbt`, `reflink`, `inobtcount`, `bigtime` and sparse inodes |

Each has its `.manifest` (what the kernel saw). 512 MiB unpacked, about 2.6 MB packed in total.

## Dirty volumes (`xfs-images-dirty.tar.xz`)

Thirteen volumes (300 MiB) shut down by the Linux 6.8 kernel with `xfs_io -x -c "shutdown -f"` right after a burst of changes: the transactions are committed in the log but not written in place. `xfs-dirty-NAME.manifest` is what the **kernel** sees after replaying its own log on a copy: the oracle for the engine's replay (`tests/all/xfs_recover.rs`, `tools/judge_xfs_recover.sh`). Made by `tools/make_dirty_xfs.sh` (data from `tools/base/data.py`).

| Names | What the burst does |
|---|---|
| `create`, `delete`, `rename`, `extents`, `dirs`, `xattr` | Create, delete and rename files; many extents; large folders; extended attributes (default mkfs, V5). |
| `plain-create`, `plain-delete` | Same, on V5 without `finobt`, `rmapbt`, `reflink`, `inobtcount`, `bigtime` and sparse inodes. |
| `1k-rename`, `1k-extents` | 1 KiB blocks (8 KiB folder blocks for `1k-rename`). |
| `nrext64-extents` | Large extent counters. |
| `4kn-create` | 4 KiB sectors. |
| `rmap-delete` | `rmapbt=1`. |
