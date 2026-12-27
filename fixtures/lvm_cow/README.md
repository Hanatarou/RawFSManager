# lvm_cow: LVM2 snapshots, caches and writecache made by the real lvm2

`lvm_cow-images.tar.xz` holds `lvm_cow/<case>.pv<N>.img.gz` (the physical volumes of a case) and
`lvm_cow/EXPECT` (`case vg lv size sha256`, of the device as the kernel presents it). Made with
lvm2 2.03.16 on a Linux 6.8 kernel (qemu VM, no udev: `udev_sync`, `udev_rules` and `monitoring` off),
data from `tools/base/data.py` `blob`, fixed ext4 UUID and hash seed.

| Case | What it is |
|---|---|
| `snap` | An old-style snapshot pair of one origin (`snap1` 16 KiB chunks, `snap2` 64 KiB), the origin written after each, and `snap1` written itself. |
| `cache-writethrough`, `cache-writeback` | `lvconvert --type cache --cachevol`, with the cache mode named; data written through the cache. |
| `cachepool` | `cache-pool` plus `lvconvert --type cache --cachepool`. |
| `writecache` | `lvconvert --type writecache --cachevol` (the cachevol deactivated first). |

| `integrity` | `raid1` with `--raidintegrity y` (dm-integrity under each leg), made on a GitHub Actions Linux runner (`tools/lvm_integrity.sh`); the no-KVM VM could not format it. |

Used by `tests/all/lvm_cow.rs`.
