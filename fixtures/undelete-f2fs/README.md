# F2FS deleted-file test images

Images for the "recover deleted files" tests of the F2FS engine. Made **once**
inside the Linux VM job by the kernel's own F2FS driver (`mkfs.f2fs`, mount,
deterministic files from `tools/base/data.py` `blob(seed, n)`, deletion), then
checked with `fsck.f2fs --dry-run` and stored as one `.tar.xz` (paths relative
to `fixtures/`). Tests only unpack them; nothing in the test suite creates an image.

| File | What it is |
|---|---|
| `undelete-f2fs.tar.xz` | The nine images (128 MiB, sparse) and one `.manifest` each. |
| `MANIFEST.sha256` | SHA-256 of the tarball. |
| `gen_guest.py` | The script run in the VM (scenarios below). |
| `gen.sh` | Runs it through `tools/linux_vm_job.sh`, gates every image on `fsck.f2fs`, packs. Run it only to rebuild the base on purpose. |

## Images

| Image | What was done | What the test expects |
|---|---|---|
| `undel-f2fs-clean` | Files and folders deleted, nothing written after; copied after the sync. | Every file back exact, from the free node blocks (confidence 90). |
| `undel-f2fs-oldcp` | Two files removed after the last unmount, one checkpoint after that; copied while mounted. | The older checkpoint pack still holds the file (`Origin::OldTree`, 95). |
| `undel-f2fs-sync2` | As clean, copied after the unmount, which writes two more checkpoints. | Files still come from the free node blocks. |
| `undel-f2fs-onecp` | Created and deleted inside one checkpoint interval. | Only names (stale folder entries), metadata only. |
| `undel-f2fs-over` | Deleted, then a large file reuses the freed blocks. | Never called good; inline files survive. |
| `undel-f2fs-many` | Many small (inline) files, some deleted from a live folder, then a folder removed. | All deleted files exact, folder chain linked. |
| `undel-f2fs-comp` | Compressed files deleted. | Content as the filesystem reads it, flagged compressed. |
| `undel-f2fs-enc` | Encrypted files deleted. | Ciphertext, flagged, placeholder names. |
| `undel-f2fs-orphan` | A file deleted while open (orphan list of the checkpoint). | `Origin::InodeTable`, confidence 100, exact. |

The tests compare with `dump.f2fs -I <nid>` (the tool scans the whole disk for
the nid) when it exists; a missing tool skips that test unless `RAWFS_REQUIRE_TOOLS` is set.
