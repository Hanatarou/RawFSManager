# fixtures/undelete-ufs

UFS1 and UFS2 volumes that **FreeBSD 15.1** and **NetBSD 10.2** themselves
filled, emptied (`rm`) and checked (`fsck_ffs -n`) inside VMs
(`tools/fbsd_job.sh`, `tools/make_ufs_undel_netbsd.sh`). Used by
`tests/all/undelete_ufs.rs`. Made once by `gen.sh` (it runs both VMs and packs
the result); the tests only extract `ufs-undelete-images.tar.xz` (paths
`undelete-ufs/...`, done by `tests/all/fixture_base.rs`). `MANIFEST.sha256` has
the SHA-256 of every image and manifest and of the tarball.

`gen.sh` always produces new images: the kernels put their own random
generation numbers, file system ids and the clock in them, and the NetBSD log
keeps what its timing left. What is reproducible is the packing:
`REPACK=<dir with the images> ./gen.sh` gives the stored tarball byte for byte
from the images it holds (checked), which is how the stored tarball and
`MANIFEST.sha256` were made from the last full run.

Images are named `<variant>-<scene>`:

| variant | what | size |
|---------|------|------|
| u2 | FreeBSD `newfs -O2` (UFS2, no soft updates) | 32 MiB |
| u2su | `-O2 -U` (soft updates) | 32 MiB |
| u2j | `-O2 -j` (soft updates journal, SU+J) | 32 MiB |
| u1su, u1, u1j | UFS1: `-O1 -U`, `-O1`, `-O1 -j` (newfs accepts the journal on UFS1) | 32 MiB |
| u2gj, u1gj | `-O2 -J` / `-O1 -J` on a gjournal provider: 128 MiB journal (the smallest `gjournal label` accepts) behind a 32 MiB file system; the image is the whole provider with its metadata sector | 160 MiB |
| nbw2, nbw1 | NetBSD `newfs -O2` / `-O1`, mounted `-o log` (WAPBL log of 4 MiB inside the file system; 1 MiB, the default, in `fill`) | 32 MiB |
| nb2, nb1 | NetBSD `newfs -O2` / `-O1`, no log | 32 MiB |

| scene | what happened after the files were removed |
|-------|---------------------------------------------|
| clean | nothing (NetBSD also: `clean2` removes the folder tree in a commit of its own, `clean3` creates the files in two commits; only for `nbw2`) |
| part  | two more files of 400 000 bytes were written |
| fill  | files of 1 000 000 bytes were written until the volume was full |

Content before the removal (all data from `tools/base/data.py` `blob(seed, n)`):
`keep/k1` (kept), `gone/{small,mid,big,tail,empty}` (3000, 70000, 1500000, 5000
and 0 bytes; `big` needs indirect blocks), `many/e000..e039` (300 to 1743
bytes) and `tree/a/t0`, `tree/a/b/t1`, `tree/a/b/c/t2` (a folder tree that was
removed whole). A commit (`sync`, with a pause) separates the creation from the
removal, so a journal can hold the metadata of before. `<name>.manifest` has
`F|path|size|sha256|inode` for what stayed and `D|path|size|sha256|inode` for
what was removed (taken before the removal). `<name>.fsck` is the output of
`fsck_ffs -n` after the unmount (exit 0, nothing to fix) of the system that made
the image; the NetBSD images also have `<name>.dumpfs` (`wapbl` lines: where the
log is and how big). The tests read the saved verdicts and, when a local
`fsck_ffs` exists (`RAWFS_NBSD_FSCK`, `/tmp/ufs42-judge2/fsck_ffs`, the build of
`tools/judge_ufs42.sh`), run it too.

## What each system leaves of a removed file (as seen in these images)

- **FreeBSD 15, UFS1 and UFS2, with or without soft updates** (`u2`, `u2su`,
  `u1`, `u1su`): the freed inode keeps owner and times, but mode, size and block
  pointers are zero, and the directory entry is cleared, name included. Nothing
  says where the data was: every file is *Metadata only* and unnamed. UFS1 differs
  from UFS2 in nothing that matters here.
- **FreeBSD SU+J** (`u2j`, `u1j`): the journal keeps the parent folder, the mode
  and the blocks of every removed file but not its size and not its name.
- **FreeBSD gjournal** (`u2gj`, `u1gj`): the journal records hold the inode
  blocks, the directory blocks and the file data of before the removal, in
  order; the 128 MiB journal never wrapped here, so every removed file comes
  back whole with its name and folder, also when the blocks were taken by other
  files afterwards (`part`, `fill`): the data is read from the journal.
- **NetBSD 10, UFS1 and UFS2, no log** (`nb2`, `nb1`): the inode is cleared like
  on FreeBSD (mode, size, pointers), but the directory entries stay: a removed
  entry is merged into the length of the entry before it, its name and inode
  number still there. Only an entry that was first in its 512 byte block keeps
  the name without the inode number. So names and times survive, content does not.
- **NetBSD WAPBL** (`nbw2`, `nbw1`): the same, plus the log. WAPBL restarts its
  log at the beginning each time it has drained, so a later transaction
  overwrites the start of the earlier ones and the record headers there; how
  much of the old copies of inode, directory and pointer blocks is left depends
  on how long the later transactions were and on the commit timing of that run.
  The stored images show the range: `nbw2-clean`, `nbw2-clean3` and `nbw1-clean`
  (UFS2 and UFS1) kept the old inode copies of every file, so 47 come back
  *Recoverable* with their names and folders; `nbw2-clean2` (the tree removed in
  its own commit) kept 3; `part` kept none (the files were written over and the
  log restarted) and `fill` lapped the log (metadata only, some entries absent).
  Every image is exactly what the scan finds; the tests assert the numbers.
