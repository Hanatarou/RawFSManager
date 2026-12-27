# fixtures/undelete-apfs

APFS containers with deleted files made by **real macOS** (GitHub macOS runner,
`tools/undel_make_mac.sh`, started through
`.github/workflows/macos.yml`), used by `tests/all/undelete_apfs.rs`. Made once by
`gen.sh`; the tests only extract `apfs-undelete-images.tar.xz` (paths
`undelete-apfs/...`, by `tests/all/fixture_base.rs`). `MANIFEST.sha256` has the
SHA-256 of every file. The image is the GPT partition of a 24 MiB disk image
formatted by `hdiutil` (`diskutil` "APFS"); macOS's own `fsck_apfs` ran on the
runner before the images were detached (see the log of the run); on Linux the
container is checked by the program's own checker (`tests/all/apfs_judge.rs`),
because `fsck_apfs` exists only on macOS.

| image       | content |
|-------------|---------|
| apfs-clean  | files written, then removed with `rm` (and the volume detached) |
| apfs-fill   | the same, then 80 files of 500 000 bytes written until the volume was full |
| apfs-fq0    | `fq/*` (6 files of 1 000 000 bytes, one of 200 000, 20 of 300 to 4 300, one of 200) removed, `sync`, detached at once |
| apfs-fq1    | the same, removed one big file per transaction (`sync` and a pause between), the small ones last |
| apfs-fq3    | the same, removed one by one without a pause, detached without a `sync` |
| apfs-fqw    | `fq/*` removed, detached at once, after the free space was written until full |

`<name>.manifest` (`D|K<TAB>path<TAB>size<TAB>sha256`) is the state before the
removal. Files: `d/*` (empty, small, text, 3 MB fragmented big file, sparse,
extended attribute, compressed with `ditto --hfsCompression`, a clone made with
`cp -c`, a hard link), `many/e000..e149`, `tree/...` (removed whole), `keep/*`.

**Snapshots.** A macOS runner cannot create an APFS snapshot: `fs_snapshot_create`
is refused by AMFI even with SIP off and the `com.apple.developer.vfs.snapshot`
entitlement, and `tmutil localsnapshot` fails with "RPC version wrong". Snapshot
recovery is therefore tested on `fixtures/apfs-snap.img` (made by the Linux apfs
driver with the snapshots s1..s3, manifests `apfs-snap.*.tsv`).

**Free queue and reaper (evidence, `tools/undel_make_mac2.sh`).** On every macOS image
the main free queue of the space manager (`sm_fq[SFQ_MAIN]`, at offset 0xF0 of the space
manager; the count is the number of blocks) holds the blocks that the last three or four
transactions freed, and **every one of them is still marked in use in the bitmap** (checked
block by block on all the images; the unit test `free_queue_blocks_are_marked_used_and_judged_free`
of the engine does it again). The entries of older transactions have been applied to the bitmap.
So a deletion done in the last transactions is invisible to a judgement that reads only the
bitmap: on `apfs-clean` the files of the older checkpoints were all called lost, and with the
queue counted as free nearly all of them come back byte exact. The data of the 20 small files, the 200 000
byte file and the tree nodes of the older checkpoints are in the queue of `apfs-fq1` and `apfs-fq3`
(the 1 000 000 byte files were removed too early: the checkpoint ring keeps only the three
older checkpoints, so they are not found, which is why they have no checks). The reaper
object (`nx_reaper_oid`) of every image has `nr_head = nr_tail = 0` and no reap list: it works
only on volumes and snapshots that are being deleted, so it holds nothing of removed files.
The only other objects of the checkpoint are the space manager and the two free queue trees.
