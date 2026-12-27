# ZFS deleted-file test images

Test pools for the ZFS deleted file search (`src/fs_zfs_undel.rs`). They are
made **once** by `gen.sh` and stored here as a `.tar.xz`. Tests and manual
checks only unpack them; nothing in the test suite creates an image. The
assertions of `tests/all/undelete_zfs.rs` describe these exact images, so run
`gen.sh` only to rebuild the base on purpose.

| File | What it is |
|---|---|
| `zfs-undelete-images.tar.xz` | The images, manifests and `zdb` outputs below. It unpacks into `undelete-zfs/`. |
| `MANIFEST.sha256` | SHA-256 of every unpacked image and manifest and of the tarball. |
| `gen.sh` | How the images were made (cargo, the base ZFS fixtures and zdb). |

## How they were made

Each pool starts as one the OpenZFS kernel made (`fixtures/zfs-w-*.img`,
`fixtures/crypt/zfs-enc.img`). The project's own ZFS writer then gives it a
history: files and folders written, snapshots taken, things deleted (the
ignored test `make_fixtures` of `tests/all/undelete_zfs.rs`). For the images
with overwritten blocks, the blocks of a file are overwritten on the host while
the file is still there, which is what a later allocation would have done to
them. The writer reuses freed space at once, unlike OpenZFS, which keeps the
last transaction groups intact, so in these pools the older uberblock source
sees the state just before the last change (one change deletes everything).
`gen.sh` then lets `zdb -bcc` check the pools nobody damaged on purpose; the
output is stored as `<name>.check`. It finds no checksum or block count error; in `snap` and `enc` (the pools with snapshots) it also reports 4 KiB of allocated space that nothing refers to, left by the writer (not investigated; it does not touch what the search reads).

## Images

| Image | What it is |
|---|---|
| `snap` | Pool `rfws`. The snapshot `s1` (made with the pool) holds `old.bin` and `kept.txt`; `s2` (recursive, also of the child dataset `kid`) holds a folder tree. After `s2`, the tree, `kid/inside.bin`, `old.bin` and `kept.txt` are deleted, `mod.txt` is rewritten and `moved.bin` is renamed (those two are not deleted). |
| `old` | Pool `rfwd`, no snapshot. A folder `gone` with files (one rewritten once, one empty, a tree two folders deep) is deleted by one change; `keep.bin` stays. Only older uberblocks remember it. |
| `over` | Pool `rfwd`. Files in `gone`, deleted by one change, with blocks overwritten first: `v.bin` one data block, `w.bin` all its blocks, `x.bin` one of the two copies of its indirect block, `u.bin` both copies, `y.bin` the first block, `t.txt` (compressed) the first block, `z.bin` untouched. |
| `mirror-0`, `mirror-1` | Pool `rfwm`, a two way mirror. `m1.bin` has a bad block on the first side only, `m2.bin` on both. Open both together. |
| `enc` | Pool `rfenc`. The dataset `pass` is encrypted (passphrase `correct horse battery`): `pass/e` is deleted after the snapshot `es`, `pass/g` only exists in an older uberblock. |

Every image has `<name>.manifest`, one line per entry: `F|path|size|sha256` for
a file the writer made (its content as it was when deleted, or as it is now for
files that stay) and `D|path` for what it deleted afterwards (a folder is
`D|dir/`).

## How the tests use them

`tests/all/undelete_zfs.rs` opens an image read only, runs the search and
asserts the exact candidates: names, origin (snapshot, older uberblock), state,
confidence, lost blocks and the SHA-256 of the copy against the manifest; for
the damaged images it asserts which blocks come back as zeros and that nothing
that failed its checksum is ever passed off as data. The judge is `zdb`: its
listing of each snapshot against the live dataset, and of every older state it
can open with `-t <txg>`, must give the same files as the search. The judge is
skipped when zdb is missing, and a failure when `RAWFS_REQUIRE_TOOLS` is set.
The pools the kernel made (`zfs-basic.img` and others) are searched too: its
snapshot `snap1` gives `noise.bin` back.

## Checking by hand on Windows

1. Unpack: `tar -xJf zfs-undelete-images.tar.xz` (the `tar.exe` of Windows 10 and 11).
2. Open an image (for `mirror`, both files) in RawFSManager and choose **Recover deleted files...**.
3. Compare the list with the manifest and copy a few files out.
