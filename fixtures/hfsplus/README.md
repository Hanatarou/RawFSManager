# HFS+ test images

Test volumes for the HFS+ / HFSX engine. They are made **once** and stored here
as `.tar.xz` files. Tests and manual checks only unpack them; nothing in the
test suite creates an image.

| File | What it is |
|---|---|
| `hfsplus-images.tar.xz` | The four disk images below (121 MB unpacked, about 0.2 MB packed). |
| `hfsplus-tree.tar.xz` | The source tree every Linux-made image was filled from. The read tests compare the volume against it. It has symbolic links, so on Windows unpack it only if you need it. |
| `MANIFEST.sha256` | SHA-256 of every image and tarball. |
| `gen.sh` | How the images were made (Linux VM, `mkfs.hfsplus`, the kernel driver). Run it only to rebuild the base on purpose. |

## Images

| Image | Size | Layout |
|---|---|---|
| `hfsplus-linux.img` | 48 MiB | HFS+, no journal, 4 KiB blocks, filled by the Linux kernel driver. |
| `hfsplus-linux-j.img` | 48 MiB | HFS+ with a journal (never used), filled by the Linux kernel driver. |
| `hfsplus-decmpfs.img` | 16 MiB | Journaled; one file per decmpfs compression type (3, 4, 7, 8, 9, 10, 11, 12, plus the stored-raw variants). |
| `hfsplus-mac.img` | 4 MiB | Made by macOS (dfvfs test data). The only image not made by Linux. |

All of them pass `fsck.hfsplus -f -n`.

## What is inside the two Linux images

- `sizes/` files of 0, 1, 511, 512, 4095, 4096, 4097, 65536 and 1048579 bytes, and `sizes/big` (9 MiB + 1).
- `many/` 3000 small files (`entry-00000.txt` ... `entry-02999.txt`), to exercise a large catalog.
- `names/` a 255-character name, composed and decomposed accents, Hangul, an emoji, mixed case and a colon.
- `deep/` nesting down to 12 levels, `empty-dir/`, and `frag/` (a file written into fragmented free space, so it needs overflow extents).
- `links/` hard links (`target`, `hard2`, and `hard3` at the root) and three symbolic links (relative, absolute, long).
- `text.txt` owner 501:20, mode 0600, extended attributes (`user.small`, `user.big`, `osx.com.example.mac`) and a resource fork.
- `sizes/s1` is immutable and `sizes/s511` is append-only.

Every file's content is deterministic: each 4 KiB block starts with a SHA-256 of
(file seed, block number) and is filled with repeating text. No two blocks are
equal, so a wrong extent or a short copy is always detected, and the images
still compress to a few hundred KB.

## Checking by hand on Windows

1. Unpack: `tar -xJf hfsplus-images.tar.xz` (the `tar.exe` that ships with Windows 10 and 11).
2. Open an image in RawFSManager. It should be detected as HFS+ (or HFSX).
3. Compare the listing with the table above. Extract `sizes/big` and `text.txt` and compare their SHA-256 with the source tree.
4. For a write check, work on a copy of the image, then run `fsck.hfsplus -f -n` on it from Linux or macOS.

## Extra images (`hfsplus-images-more.tar.xz`)
hfsplus-linux-x (HFSX), -w (journaled, writer tests), -512 (512-byte blocks), -16k (16 KiB blocks). Made with `ONLY=more tools/base/hfsplus_gen.sh` (or `tools/base/hfs_more.sh`); all pass `fsck.hfsplus -f -n`.
