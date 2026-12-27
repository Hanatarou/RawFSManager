# btrfs deleted-file test images

Test volumes for the btrfs deleted file search (`src/fs_btrfs_undel*.rs`). They
are made **once** by the Linux kernel (loop device, mount, write, snapshot,
delete, umount) and stored here as a `.tar.xz`. Tests and manual checks only
unpack them; nothing in the test suite creates an image. Rebuilding the images
changes them (the kernel decides where blocks go and which old roots remain),
and the assertions of `tests/all/undelete_btrfs.rs` describe these exact
images, so run `gen.sh` only to rebuild the base on purpose.

| File | What it is |
|---|---|
| `btrfs-undelete-images.tar.xz` | The images, manifests and `btrfs check` outputs below. It unpacks into `undelete-btrfs/` (each image is 128 MiB, sparse). |
| `MANIFEST.sha256` | SHA-256 of every unpacked image and manifest and of the tarball. |
| `gen.sh` | How the images were made (needs root, loop devices, btrfs-progs 6.x and python3). |

## Images

| Image | What it is |
|---|---|
| `snap` | Files and a folder tree deleted while a read-only snapshot still holds them. |
| `old` | The same without a snapshot: only the older roots named by the backup roots of the superblock remember them. |
| `comp` | zstd, zlib and lzo files, with and without a snapshot. |
| `patch` | Freed extents overwritten on the host after the deletion (found by parsing the chunk tree): the checksums must catch it. |
| `over` | Files deleted, then the device filled so another allocation took their space. |
| `nocow` | A file without checksums (`chattr +C`) deleted: its data can never be called verified. |
| `leaf` | Files deleted, then more commits than the four backup roots keep: only leftover metadata leaves remember them. |
| `xxhash`, `sha256`, `blake2` | Like `old` with the checksum type named. |
| `raid1-a`, `raid1-b` | Like `snap` on two devices, data and metadata raid1. Open both together. |

Every image has `<name>.manifest`, one line per entry: `F|path|size|sha256` for a
file the test made (its content, as it was when deleted) and `D|path` for what it
deleted afterwards (a folder is `D|dir/`). `<name>.check` is the output of
`btrfs check --readonly` on the image, which passed for all of them.

## How the tests use them

`tests/all/undelete_btrfs.rs` opens an image read only, runs the search and
asserts the exact candidates: names, origin (snapshot, older tree, free space),
state, confidence and the SHA-256 of the copy against the manifest; for the
damaged images it asserts which extents are lost and that nothing lost is ever
passed off as data. The judges are the real tools: `btrfs restore -s` (snapshots)
and `btrfs restore -t <backup tree root>` (older roots) must give the same files
as the search; they are skipped when btrfs-progs is missing, and a failure when
`RAWFS_REQUIRE_TOOLS` is set.

## Checking by hand on Windows

1. Unpack: `tar -xJf btrfs-undelete-images.tar.xz` (the `tar.exe` of Windows 10 and 11).
2. Open an image (for `raid1`, both files) in RawFSManager and choose **Recover deleted files...**.
3. Compare the list with the manifest and copy a few files out.
