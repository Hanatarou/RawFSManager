# ext4 test images

Made once by `gen.sh` (host `mke2fs`, checked with `e2fsck`; data from `tools/base/data.py`, so the output is deterministic and compresses well). Tests only unpack them.

| File | What it is |
|---|---|
| `ext4-images.tar.xz` | `ext4.img` (16 MiB, ext4, 1 KiB blocks, 256-byte inodes, label DATA, demo tree) and `disk-gui.img` (96 MiB GPT disk with an ext4 1 KiB and an ext4 4 KiB partition). About 120 KB packed. |
| `MANIFEST.sha256` | SHA-256 of the unpacked images and of the tarball. |

Most ext4 tests make their own blank volume at test time; only `ext4_roundtrip` uses these images.

## Checking by hand on Windows

1. Unpack: `tar -xJf ext4-images.tar.xz`.
2. Open `ext4.img` or `disk-gui.img` in RawFSManager and compare with the demo tree in `gen.sh`.
