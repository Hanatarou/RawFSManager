# LVM2 test images

Physical volumes made **once** by the real `lvm2` tools on loop devices, with an ext4 file system written inside each logical volume by `mkfs.ext4 -d`. `EXPECT` holds, for every logical volume, the size and SHA-256 of the device **as the Linux kernel presents it**, so the tests can compare what the engine maps with what the kernel mapped. Tests only unpack them.

| File | What it is |
|---|---|
| `lvm-images.tar.xz` | `lvm/<case>.pv<N>.img.gz` (the physical volumes of a case) and `lvm/EXPECT`. About 0.3 MB packed. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How they were made (Linux VM with `dm-*`, loop and the `lvm2` tools). Run it only to rebuild the base on purpose. |

`EXPECT` lines are `case vg lv size sha256`.

| Case | Layout |
|---|---|
| `linear` | One 30 MiB LV across two 24 MiB PVs (32 KiB extents). |
| `striped` | Two stripes of 64 KiB. |
| `mirror` | Legacy `mirror` type, one leg per PV, in-memory log. |
| `raid1` | `raid1` (dm-raid, with `_rmeta_`/`_rimage_` sub-volumes). |
| `thin` | A thin pool (64 KiB chunks) with a thin volume `thin1`, its snapshot `snap1` (taken, then `thin1` written again so they differ) and a thin volume `ext1` over the external origin `base` (read-only LV). |
| `raid0` | `raid0`, three stripes of 64 KiB. |
| `raid4` | `raid4`, two data stripes and one parity PV. |
| `raid5ls`, `raid5la`, `raid5rs`, `raid5ra` | `raid5_ls`, `_la`, `_rs`, `_ra` (the four layouts; `rs` with a 32 KiB stripe). |
| `raid6zr`, `raid6nr`, `raid6nc` | `raid6_zr`, `_nr`, `_nc` (five PVs). |
| `raid10` | `raid10`, two stripes of two mirrors (four PVs). |

Each raid case holds an ext4 volume with the same tree as the others. Used by `tests/all/lvm_raidn.rs` too.

Used by `tests/all/lvm.rs` (`images_made_by_lvm2_read_as_the_kernel_reads_them`).
