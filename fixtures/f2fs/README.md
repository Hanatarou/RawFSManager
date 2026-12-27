# F2FS test images

Test volumes for the F2FS engine. They are made **once** and stored here as a
`.tar.xz`. Tests and manual checks only unpack them; nothing in the test suite
creates an image.

| File | What it is |
|---|---|
| `f2fs-images.tar.xz` | The three images below (320 MiB unpacked, about 0.2 MB packed). |
| `MANIFEST.sha256` | SHA-256 of every image and of the tarball. |
| `gen.sh` | How the images were made (Linux VM, `mkfs.f2fs`, the kernel driver). Run it only to rebuild the base on purpose. |

## Images

| Image | Size | Layout |
|---|---|---|
| `f2fs-plain.img` | 128 MiB | No optional feature. The source tree, extended attributes (inline and in a node), an ACL, a hard link, an immutable and an append-only file. |
| `f2fs-comp-zstd.img` | 128 MiB | `extra_attr` + `compression`, mounted with `compress_algorithm=zstd`. The same tree under a folder marked `chattr +c`, so its files are stored compressed. |
| `f2fs-encrypted.img` | 64 MiB | Made with the `encrypt` feature. The kernel run could not add a key, so it has the feature flag but no encrypted folder. Real encrypted contents are in the `crypt` images, not here. |

All of them pass `fsck.f2fs -f --dry-run`.

## What is inside

- `empty`, `small` (100 bytes), `inline-max` (3000), `block4k`, `medium` (300,000), `big` (5 MiB + 123).
- `sparse` with holes at the start, in the middle and at the end.
- `deep0/.../deep9/leaf`, and `many/` with 1500 small files plus one with a 255-character name.
- A Unicode name, a short and a long (1200-character) symbolic link.
- `small` has `user.small`, `user.big` (3000 bytes) and `medium` has `trusted.t`; `medium-hard` is a hard link.
- `inline-max` is owned by 1234:5678, mode 0640; `block4k` has an ACL for user 1234.
- `prot/immutable` and `prot/append`.

The tree is deterministic (a fixed byte pattern per file and block, no random
data). The tests rebuild the same tree with `tools/make_test_images_f2fs.sh
--tree DIR` to compare against the volume.

## Checking by hand on Windows

1. Unpack: `tar -xJf f2fs-images.tar.xz` (the `tar.exe` that ships with Windows 10 and 11). It needs about 320 MiB of free space.
2. Open an image in RawFSManager. It should be detected as F2FS.
3. Compare the listing with the table above and extract a few files.
4. For a write check, work on a copy of the image, then run `fsck.f2fs -f --dry-run` on it from Linux.

## Extra images (`f2fs-images-more.tar.xz`)
f2fs-kernel, f2fs-comp-lzo, f2fs-comp-lz4, f2fs-comp-lzo-rle, f2fs-casefold, f2fs-fsync-pending, f2fs-orphan. Made by the kernel in the VM with `ONLY=more tools/base/f2fs_gen.sh`; all pass `fsck.f2fs`.

| `f2fs-images-zoned.tar.xz` | A volume on a zoned device: `f2fs-zoned.meta.img` (128 MiB regular device), `f2fs-zoned.dev1.img` (2 GiB zoned device as a file, 32 zones of 64 MiB, written part only), `f2fs-zoned.wp` (write pointer per zone, in blocks), `f2fs-zoned.manifest` (what the kernel saw). Made by `tools/make_f2fs_zoned_linux.sh` in the VM. |
