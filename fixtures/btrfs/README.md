# btrfs test images

Made once by `gen.sh` (host `mkfs.btrfs --rootdir`, checked with `btrfs check`; data from `tools/base/data.py`, so the output is deterministic and compresses well). Tests only unpack them.

| File | What it is |
|---|---|
| `btrfs-images.tar.xz` | `btrfs.img` (about 117 MiB, demo tree). About 120 KB packed. |
| `MANIFEST.sha256` | SHA-256 of the unpacked image and of the tarball. |

Most btrfs tests make their own blank volume at test time; only `btrfs_roundtrip` uses this image. `gen.sh` is shared with ext4 and writes both sets.

## Checking by hand on Windows

1. Unpack: `tar -xJf btrfs-images.tar.xz`.
2. Open `btrfs.img` in RawFSManager and compare with the demo tree in `gen.sh`.
