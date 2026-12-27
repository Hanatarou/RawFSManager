# ReiserFS test images

Volumes written by the real ReiserFS kernel driver and checked with `reiserfsck --check` ("No corruptions found"). Made **once** by `gen.sh`; file data comes from `tools/base/data.py` (deterministic, compressible). Tests only unpack them.

| File | What it is |
|---|---|
| `reiserfs-images.tar.xz` | `reiserfs-a.img`, `reiserfs-b.img` (300 MiB, mostly empty) and for each `.manifest` (hex path, size, SHA-256), `.dirs`, `.links`. About 1 MB packed. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How they were made (qemu VM with a Linux 5.15.150 kernel and the driver rebuilt as described below). |

| Image | Layout | Used by |
|---|---|---|
| `reiserfs-a.img` | Format 3.6, r5 hash, label `Reisera`, fixed UUID. Files of many sizes (tails and unformatted nodes: 0, 1, 3000, 4096, 4097, 5000, 123,456 bytes and 300 files of 37..11,100 bytes), a long name, a hard link, a symbolic link, a FIFO, a device node, a user xattr and a POSIX ACL, and a sparse 5 GiB file whose last 3 bytes are `end`. | `tests/all/reiserfs.rs` (`the_kernel_volume_3_6_reads_back_and_is_found_by_the_probe`) |
| `reiserfs-b.img` | Format 3.5 (`mkreiserfs --format 3.5`), same tree without xattrs, ACLs and the sparse file (the 3.5 format has none of them). | the 3.5 test in the same file |

## About the driver used

The stock Linux driver cannot mount a freshly made **3.5** volume: `is_leaf()` rejects a folder item whose length is below `entries * IH_SIZE` (24 bytes per entry), but a 3.5 folder item has unpadded names (the root folder is 35 bytes for 2 entries) and `DEH_SIZE + 1` (17) bytes is the real minimum. The same check is in 5.15 and in 6.8. `tools/reiserfs_is_leaf.patch` corrects that one comparison; the module was rebuilt out of tree from the 5.15 sources against the 5.15.150 headers and loaded in the guest. Everything else is the stock driver. Both images were made with it (the 3.6 one does not depend on the change).

`reiserfsprogs` 3.6.27 (`mkreiserfs`, `reiserfsck`). The mkfs UUID is fixed for the 3.6 image; timestamps are not reproducible, the tree and its hashes are.
