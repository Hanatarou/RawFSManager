# RomFS test image

Made **once** by `genromfs` (the reference tool) from a small tree. Tests only unpack it.

| File | What it is |
|---|---|
| `romfs-images.tar.xz` | `romfs-a.img` (129 KiB), `romfs-a.manifest` (path in hex, size, SHA-256 of every regular file) and `romfs-a.dirs` (the folders, hex). About 2 KB packed. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How it was made (`tools/make_romfs_linux.sh`, `genromfs` 0.5.x; file data from `tools/base/data.py`, deterministic). |

Tree: `Docs/readme.txt` (5000 bytes), `Docs/Sub/deep.bin` (123,456), `zero.bin` (0), `one.bin` (1), `bin/tool` (2048, mode 0755) and a symbolic link `link` -> `Docs/readme.txt`. Volume name `RomA`.

Used by `tests/all/romfs.rs` (`the_genromfs_fixture_reads_back`). RomFS is read only in RawFSManager.
