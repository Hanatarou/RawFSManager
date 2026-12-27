# XFS deleted-file test images

Images for the "recover deleted files" tests of the XFS engine. They are made
**once** and stored here as one `.tar.xz` (paths relative to `fixtures/`, so the
test start unpacks them next to the other families). Tests only unpack them;
nothing in the test suite creates an image.

| File | What it is |
|---|---|
| `undelete-xfs.tar.xz` | The nine images (sparse, 300 MiB to 1 GiB unpacked) and one `.manifest` each. |
| `MANIFEST.sha256` | SHA-256 of the tarball. |
| `gen_guest.py` | Makes the images with the kernel: `mkfs.xfs`, a loop mount, deterministic files from `tools/base/data.py` `blob(seed, n)`, deletion the way a user does it. |
| `gen.sh` | Runs `gen_guest.py` (V5 on a host that mounts XFS V5, V4 in the Linux VM job, whose kernel still mounts V4) and packs the result. Run it only to rebuild the base on purpose. |

## Images

Every image was written by the Linux XFS driver, unmounted, and accepted by
`xfs_repair -n`. Where the log is described as cleared, the internal log was
overwritten with zeros after the unmount, so only what the volume itself keeps
is left to find (`xfs_repair -L` is not used: it rebuilds the free-space trees
over the blocks just freed).

| Image | Volume | What was done | What the test expects |
|---|---|---|---|
| `undel-xfs-v5-log` | V5, 300 MiB | A tree (nested folders, small, medium, sparse and a 300-extent file) created, flushed, deleted, unmounted. The log is kept. | Every file and folder from the log, bytes and sizes exact (`Origin::Log`). |
| `undel-xfs-v5-bare` | V5, 300 MiB | Same, log cleared. | Freed-inode remnants: sizes estimated, content a correct prefix by 64 KiB chunk; the many-extent file is metadata only (its extent list was in a B-tree fork, which XFS zeroes on free). |
| `undel-xfs-v5-small` | V5, 1 GiB, 12 groups, no reverse map, no reflink | Same, small groups. | Judged by walking every live inode instead of the reverse map. |
| `undel-xfs-v5-over` | V5, 300 MiB | Four 6 MiB files and a small one deleted, then one file fills all free space. | The big files are never called good (metadata only, all blocks lost); the small file keeps its blocks. |
| `undel-xfs-v5-many` | V5 | 150 files in a block folder (every third deleted), a short-form folder losing its last entry, a removed folder of 20 files. | All 50 + 20 files recoverable, folder chain linked, the short-form entry found in the stale bytes. |
| `undel-xfs-v5-reflink` | V5, reflink | A file deleted two seconds after its reflink copy was made. | Recoverable, flagged as shared, content equal to the copy. |
| `undel-xfs-v5-open` | V5 | A file deleted while open, image copied while frozen (on the unlinked list). | `Origin::InodeTable`, confidence 100, exact. |
| `undel-xfs-v4` | V4 (kernel 6.8 VM) | The V5 tree, log kept. | `Origin::Log`, confidence 85 (no checksums to verify the log). |
| `undel-xfs-v4-bare` | V4 | Same, log cleared. | Remnants and names from free-space inode chunks. |

`xfs_repair -n` on `undel-xfs-v5-open` prints `would have reset inode ... nlinks
from 0 to 1`: that is the normal state of a file deleted while open (a crash
image), not damage. All other images are clean.

The manifests (tab separated) list `gone` / `kept` / `open` entries with path,
size, SHA-256 and, for deleted files, the SHA-256 of every 64 KiB.

## Judges

The tests also compare with the real tools when they exist (`xfs_db`: the
generation of every freed inode; `xfs_logprint -t -s 0`: the inodes the log holds).
A missing tool skips that test unless `RAWFS_REQUIRE_TOOLS` is set.
