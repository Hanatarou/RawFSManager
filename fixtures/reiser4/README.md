# Reiser4 test images

Written by the real Reiser4 kernel driver and checked with `fsck.reiser4`. Made once by `gen.sh` (which uses `tools/make_reiser4_linux.sh`; file data from `tools/base/data.py`, so the content is deterministic and compresses well). Tests only unpack them.

| File | What it is |
|---|---|
| `reiser4-images.tar.xz` | Unpacks to `reiser4-a.img`, `reiser4-b.img` (128 MiB each) and, for each, `.manifest` (hex path, size, SHA-256), `.dirs`, `.links`. About 0.7 MB packed. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |

| Image | Label | Layout | Used by |
|---|---|---|---|
| `reiser4-a.img` | `Reiser4a` | format40 (on-disk 4.0.2), node40, `reg40` files: 314 files/dirs with tails and extents, hard link `/Docs/hard.txt`, symlink `/link`, a long name, empty and 1-byte files, 300 files of 37..11100 bytes, a 30 MB `big.bin` | `tests/all/reiser4.rs` (`the_kernel_volume_reads_back...`) |
| `reiser4-b.img` | `Reiser4b` | same tree, checksummed `node41` nodes (`mkfs.reiser4 -o node=node41`) | `the_kernel_volume_with_node41_reads_back` |

Both use plain `reg40` files (`-o create=reg40`): the mkfs default `ccreg40` (cryptcompress) would store everything compressed, which the engine refuses.

## How it was made

Linux 5.16.20 with the stable `reiser4-for-5.16.patch.gz` (SourceForge `reiser4-for-linux-5.x`, not the Reiser5 `v5-unstable` one, which bumps the volume to format 4.0.3 that reiser4progs 1.2.2 cannot check) built into a minimal kernel (9p, virtio, loop), booted in qemu with the host root shared over 9p. `mkfs.reiser4` 1.2.2 creates the volume (fixed UUIDs `5a1d3c00-0000-4000-8000-0000000000a1` / `...b1`), the kernel mounts it through a loop device and writes the tree, then `fsck.reiser4 -yf` must report "FS is consistent." Each image was also remounted read-only in the guest and all 310 manifest files re-hashed. Timestamps and the mkfs id inside the images are not reproducible; the tree and its hashes are.

## Checking by hand

`tar -xJf reiser4-images.tar.xz`, then `fsck.reiser4 -yf` on a copy, or open the image in RawFSManager and compare with `*.manifest`.
