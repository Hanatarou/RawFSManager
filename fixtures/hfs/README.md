# Classic HFS test images

Volumes of the classic HFS (Mac OS Standard) engine, `src/fs_hfs.rs`. They are made **once** and
stored as a `.tar.xz`; tests only unpack them (`tests/all/fixture_base.rs`).

| File | What it is |
|---|---|
| `hfs-images.tar.xz` | `hfs-a.img`, `hfs-b.img` and, for each, `.manifest` (path in hex, size, SHA-256) and `.dirs` (folders in hex). |
| `MANIFEST.sha256` | SHA-256 of the tarball and the images. |
| `gen.sh` | How they were made: Linux VM, `mkfs.hfs`, the kernel `hfs` driver (`tools/make_hfs_linux.sh`). |

| Image | Size | Layout |
|---|---|---|
| `hfs-a.img` | 64 MiB | 1536-byte allocation blocks, folders, names with MacRoman accents (`Ä`, `ä`, `é`, `É`, `Œ`, `ü`...), a file in fragmented free space (more than 3 extents, so the extents overflow tree is used). |
| `hfs-b.img` | 400 MiB | Bigger allocation blocks (6144 bytes), the same files as `hfs-a.img` and a 30 MB file. |

`fsck.hfs -n` (Apple's hfsprogs) reports "Master Directory Block needs minor repair" on both; the
catalog and bitmap checks pass. Names are kept as MacRoman bytes (the kernel driver is
mounted without a codepage module), so the manifests store them as hex.
