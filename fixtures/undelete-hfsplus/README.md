# fixtures/undelete-hfsplus

HFS+ volumes with deleted files, used by `tests/all/undelete_hfsplus.rs`. Made
once by `gen.sh` (never at test time); the tests only extract
`hfsplus-undelete-images.tar.xz` (paths `undelete-hfsplus/...`, by
`tests/all/fixture_base.rs`). `MANIFEST.sha256` has the SHA-256 of every file.
Every image was accepted by `fsck.hfsplus -fn` ("appears to be OK", saved in
`<name>.fsck`); the test runs it again when the tool exists
(`RAWFS_REQUIRE_TOOLS` makes a missing tool an error).

| image       | made by                                      | volume |
|-------------|----------------------------------------------|--------|
| hfsj-clean  | macOS (GitHub runner, `tools/undel_make_mac.sh`) | Journaled HFS+, 24 MiB |
| hfsj-fill   | macOS                                        | the same, then 80 files of 500 000 bytes written (until full) |
| hfs-clean   | macOS                                        | HFS+ without journal |
| hfsx-clean  | macOS                                        | Case-sensitive HFS+ (HFSX) |
| lx-clean    | Linux kernel hfsplus driver (`tools/undel_hfs_linux.sh`) | HFS+ without journal, 48 MiB |
| lx-fill     | Linux kernel hfsplus driver                  | the same, then 1 000 000 byte files written until full |
| hfsj-ovf    | macOS (`tools/undel_make_mac2.sh`)           | Journaled HFS+, 24 MiB: files of 12, 40 and 150 extents (`ovf/frag*`, the rest of the extents is in the extents overflow file), a live one of 40, a data fork with a resource fork of 30 extents |
| hfsj-attr   | macOS                                        | Journaled HFS+: files with 5 attributes, one with a 40 000 byte attribute (kept outside the node), a folder with an attribute, decmpfs files (a 20 000 byte one whose compressed data is in the attribute, a 900 000 byte one in the resource fork), live files with a big attribute and a compressed one |
| lx-ovf      | Linux driver (`tools/undel_hfs_linux.sh`), 48 MiB | files of 20 and 11 extents (`gone/zb100`, `gone/za50`), a live one of 12; 400 more files so the catalog nodes split |
| lx-attr     | Linux driver                                 | files with user attributes removed (`gone/z*`) |

The macOS images are the single GPT partition cut out of the disk image. The
manifest (`<name>.manifest`, `D|K<TAB>path<TAB>size<TAB>sha256`) is the state
before the removal; D = removed afterwards, K = kept. macOS files: `d/*` (empty,
small, text, 3 MB fragmented, sparse, extended attribute, compressed with
`ditto --hfsCompression`, clone, hard link), `many/e000..e149`, `tree/...` (a
tree removed whole), `keep/*`. Linux files: `gone/*`, `many/e000..e039`,
`tree/...`, `keep/k1`.

What each platform leaves, as seen here: macOS keeps the catalog nodes from
before the removal in the journal (retired transactions are not erased) and
clears the catalog space of a removed record (an unjournaled volume keeps
nothing); the Linux driver leaves records in the node space but not always their
latest state. macOS moves a removed tree into `HFS+ Private Data` under a
temporary name before it removes it.

**Overflow records and attributes.** On a macOS volume the overflow records of a removed file
come back from the journal like the catalog record (`hfsj-ovf`: the three fragmented files,
byte exact). The Linux driver erases the overflow records of a file it removes (no copy is left
anywhere in `lx-ovf`, whatever the order of removal), so those files are known only by the eight
extents of their catalog record; the catalog records themselves survive only in the node that was
split. The driver also erases the records of the files of `lx-attr`.
