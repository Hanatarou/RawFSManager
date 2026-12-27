# APFS test images

Test containers for the APFS engine. They are made **once** and stored here as a
`.tar.xz`. Tests and manual checks only unpack them; nothing in the test suite
creates an image.

| File | What it is |
|---|---|
| `apfs-images.tar.xz` | The three images and their manifests (768 MiB unpacked, about 0.6 MB packed). |
| `MANIFEST.sha256` | SHA-256 of every image, manifest and the tarball. |
| `gen.sh` | How the images were made (`mkapfs`, then filled by the linux-apfs-rw kernel module in a Linux VM, then checked with `apfsck -w`). Run it only to rebuild the base on purpose. |

## Images

All are 256 MiB containers with one volume, made by `mkapfs` and filled by the
Linux kernel module, so the layout is a real driver's and not this program's.
Each has a `.tsv` listing what the kernel saw (path, type, mode, uid, gid, link
count, size, SHA-256, extended attributes). The read tests compare against it.

| Image | Options | Volume |
|---|---|---|
| `apfs-kernel-ci.img` | default | Case-insensitive. |
| `apfs-kernel-cs.img` | `-s` | Case-sensitive. |
| `apfs-kernel-csz.img` | `-s -z` | Case-sensitive, normalization-insensitive. |

All of them pass `apfsck -w`.

## What is inside

- `dir/size_N` files of 0, 1, 100, 4095, 4096, 4097, 65536 and 1,000,000 bytes, a 4-level deep folder, and `big.bin` (20 MiB).
- `sparse.bin` (12 MiB with two data islands), and `many/` with 3000 small files.
- Unicode names: composed and decomposed accents, Japanese, `ẞ`, an emoji, a ligature and `Ω`.
- Three names of one hard-linked file, a relative and a very long symbolic link, a FIFO and a character device.
- `xattrs` with a small and a 20,000-byte extended attribute, `dir` with an attribute, `dir/size_1` setuid, `dir/size_100` owned by 1234:5678, and an empty folder.

Content is deterministic: each 4 KiB block starts with a SHA-256 of (file seed,
block number) and is filled with repeating text.

## Not here: the macOS-made containers

The tests that read containers made by macOS (compression, encryption,
snapshots, a 1 GiB file, corrupt checkpoints) use the test data of the
`dissect.apfs` project, which is AGPL. It is **not** stored or shipped in this
project: `tools/make_test_images_apfs.sh mac` downloads it into
`fixtures/apfs-mac/`. Without it those tests skip themselves.

Two containers made by macOS 26.7 for this project (so they are ours, MIT) are
stored: `fixtures/apfs-mac/macos-misc.bin.gz` (ACLs, clones, hard links, a
compressed file, a sparse file, a resource fork, extended attributes) and
`macos-dirstats.bin.gz` (a directory with directory statistics on). The
`.manifest` next to the first one has size and SHA-256 of every file.

## Checking by hand on Windows

1. Unpack: `tar -xJf apfs-images.tar.xz` (the `tar.exe` that ships with Windows 10 and 11). It needs about 770 MB of free space.
2. Open an image in RawFSManager. It should be detected as APFS.
3. Compare the listing with the `.tsv` and extract a few files.
4. For a write check, work on a copy, then run `apfsck -w` on it from Linux.

## Extra images (`apfs-images-more.tar.xz`)
apfs-snap.img with apfs-snap.{live,s1,s2,s3}.tsv (three snapshots made by the linux-apfs-rw module, `tools/make_test_images_apfs_snap.sh`) and apfs-multi.img (two volumes, VolOne and Second, 600 MiB sparse; made by mkapfs with `tools/mkapfs-2vol.patch`, `tools/make_test_images_apfs_multi.sh`). Both pass `apfsck -w`.

### Purgeable files (macOS 26.7, `apfs.util -m`)

`macos-purgeable.bin.gz`: twenty files and a folder marked purgeable by Apple's
own `apfs.util -m` (every urgency and type verb); `macos-purgeable-ops.bin.gz`:
the same after rename, move, hard link, clone, truncate, overwrite, append,
chmod, chown and extended attribute; `macos-purgeable-verbs.bin.gz`: five
marked entries. Made by the scripts in `tools/macos-sample` (`pu_experiment.sh`,
`pu2_experiment.sh`) on a real Mac runner; `fsck_apfs` accepts all three.
`fsck_apfs` does not check purgeable records, so the tests compare with what
macOS did, not with its checker.

### Folders that mark their children (`apfs.util -m -pdir`)

`macos-purgeable-folders.bin.gz`: sixteen folders marked with `-pdir` and one
more verb each (urgency, type, `-su`, `-fault`), each with a file made in it;
`macos-purgeable-children.bin.gz`: a folder per urgency with files made, moved
in, moved out, linked, appended to and overwritten. Scripts `mc_experiment.sh`
to `mc4_experiment.sh`; `purge_check.sh` asks macOS about what the engine
wrote there (flags, statistics and a real purge).

### Role volumes (pinned files)

`macos-roles.bin.gz`: a 3 GB container with four volumes made by
`diskutil apfs addVolume -role` (plain, Preboot, Recovery, VM). macOS flags
everything created in Preboot and VM volumes as pinned to the main device;
the others have no pin. Made by `pin_experiment.sh`.

### Access lists (`macos-acl.bin.gz`)

Files and folders with `chmod +a` entries (allow, deny, inheritance, users and
groups by name and by number), as `acl_experiment.sh` made them; `ls -le`
output and the user and group GUID tables are in the experiment log. The
entries are stored as `com.apple.system.Security` with big-endian fields.
`acl_check.sh` mounts an image the engine wrote and prints `ls -le` and what
the user `daemon` may read, write and execute.
