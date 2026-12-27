# VDO test images

Physical volumes made **once** by the real Linux stack: `lvcreate --type vdo` (LVM2 2.03.16) over the mainline 6.19.14 kernel's `dm-vdo`, the pool formatted by the user-space `vdoformat` of https://github.com/dm-vdo/vdo (built from git). `EXPECT` holds, for the VDO logical volume of each case, the size and SHA-256 of the device **as the Linux kernel presents it**, so the tests can compare what the engine maps with what the kernel maps. Tests only unpack them.

| File | What it is |
|---|---|
| `vdo-images.tar.xz` | `vdo/<case>.pv0.img.gz` (the physical volume of a case) and `vdo/EXPECT`. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How they were made (qemu VM with a 6.19 kernel, `tools/make_vdo_fixtures.sh`). Run it only to rebuild the base on purpose. |

`EXPECT` lines are `case vg lv size sha256` (the LV is always `vdo0` in the pool `vpool0` of the VG `vg_<case>`).

**Size.** A VDO pool cannot be small: the UDS dedup index of its smallest memory size (0.25 GB) takes about 2.7 GB (`vdoformat`: "Minimum required size for VDO volume: 2949992448 bytes" with 32 MB slabs, 3050655744 with the 128 MB slabs lvm allows). Every physical volume is therefore a sparse 3.4 GB image once unpacked (a few MB gzipped); the tests' 10-100 MB guideline cannot be met for this format.

| Case | What it holds |
|---|---|
| `fs` | 512 MiB LV, default settings (compression and deduplication on, 128 MB slabs, 2 data slabs), an ext4 file system with data that compresses, four copies of one file and other duplicated blocks, incompressible files, zero files, a sparse file and a mixed file. |
| `raw` | 1 GiB LV without a file system, written at block level: compressible data, four copies of one extent, incompressible data, zero blocks (never mapped, and zeroed in the middle of data), a block repeated 64 times, shared blocks overwritten (copy on write), and one block every ~3.2 MB so that every block map root has pages. |
| `plain` | 256 MiB LV created with `--compression n --deduplication n`, ext4 inside. |
| `sync` | 256 MiB LV with `write_policy=sync`, ext4 inside. |
| `grown` | ext4 on a 256 MiB LV, then the LV grown to 768 MiB and the pool by 256 MiB (one more slab...), the file system resized and more data written. |

Every image is the state after a clean shutdown (`vgchange -an`). Judges each case passed: the files hash as written (or the model of the raw writes hashes as the device), `e2fsck -fn`, `vdostats --verbose` shows the dedup/compression the case asks for (or no compression for `plain`), `vdoaudit` of the pool is clean before and after the re-activation, and the device hash is identical before the shutdown and after a re-activation. Non-determinism: VDO's deduplication and packing depend on write timing, so a rebuild gives different pool bytes (and new `EXPECT` hashes).
