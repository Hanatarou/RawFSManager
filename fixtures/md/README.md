# Linux software RAID (mdadm) test images

Arrays made **once** by the real `mdadm` and the Linux kernel `md` driver, each holding an ext4 volume written through the array. Tests only unpack them; nothing in the test suite creates an image.

| File | What it is |
|---|---|
| `md-images.tar.xz` | The members of every array (`md/md-<tag>-<i>.img.gz`, 24 MiB each before gzip) and the file manifest of each array (`md/md-<tag>.manifest`). About 1.5 MB packed. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How they were made (Linux VM with `md` and `loop`). Run it only to rebuild the base on purpose. |

## Arrays

`<tag>` is `<level>-<superblock>`: `12` = superblock 1.2, `10` = 1.0, `09` = 0.90.

| Tag | Layout |
|---|---|
| `raid1-12`, `raid1-09` | Mirror of 2 members, superblock 1.2 and 0.90. |
| `raid0-12` | Stripe over 3 members, 64 KiB chunks. |
| `raid4-12` | 3 members, 64 KiB chunks. |
| `raid5-12`, `raid5-10` | 4 members; 64 KiB and 128 KiB chunks; superblock 1.2 and 1.0. |
| `raid5-09` | 3 members, `right-asymmetric` layout, superblock 0.90. |
| `raid6-12` | 5 members, 64 KiB chunks. |
| `raid10-12` | 4 members, near-2 layout. |
| `linear-12` | Concatenation of 3 members. Made with a Linux 6.7.5 kernel: the `linear` personality was removed from the kernel in 6.8. |

The ext4 volume inside has a fixed UUID and hash seed; the files are `blob()` data from `tools/base/data.py` (deterministic, compressible): `a.bin`, `b.bin`, `big.bin` (2.5 MB), `d1/x`, `d1/d2/y` and 40 files `many/fNN`. `md-<tag>.manifest` lists `path (hex) <TAB> f <TAB> sha256`, taken from a read-only mount after the array was stopped and restarted.

Used by `tests/all/md_raid.rs` (`arrays_made_by_mdadm_read_back_file_for_file` and the degraded and write tests that start from these members).
