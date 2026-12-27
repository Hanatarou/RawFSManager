# Apple image container fixtures

Test images for the DMG, sparse bundle and sparse image containers
(`tests/all/container_dmg.rs`). They are made **once** and stored as
`.tar.xz`; tests only unpack them (`tests/all/fixture_base.rs`), nothing
creates an image at test time.

| File | Unpacks into | What it is |
|---|---|---|
| `container-dmg-mac.tar.xz` | `container-dmg-mac/` | Made by `hdiutil` of a real macOS (see `macos-make_dmg.sh`, workflow `.github/workflows/macos.yml`). |
| `container-dmg-local.tar.xz` | `container-dmg-local/`, `container-dmg-small/` | One raw HFS+ disk wrapped in every layout by `tools/make_dmg_local.py`. |
| `MANIFEST.sha256` | | SHA-256 of the tarballs and of every unpacked file. |
| `gen.sh` | | How both were made. |
| `macos-*.sh` | | The macOS job (`.github/workflows/macos.yml`): make the images, judge what the program wrote, probe how a sparse image grows. |
| `macos-judge-result.txt` | | What macOS said about images this program wrote (below). |

## container-dmg-mac (macOS 26, `hdiutil`)

`images/`: `udrw-*` (raw disk, no UDIF trailer: hdiutil's UDRW is a plain disk image), `udzo-*`, `udzo9-*`
(zlib level 9), `udbz-*`, `ulfo-*`, `udto-*.cdr`, `sb-*` and `sbsmall-*` (sparse bundles, 8 MiB and 1 MiB
bands), `sparse-*` (sparse images), each for HFS+ (`hfsp`) and APFS; `sparse-big` and `sb-big` (3 GiB disks with
few bands in the file), `udrw-multi` (Apple partition map), `ulmo` (LZMA,
read as an error) and `enc` (AES, read as an error).

Next to them, per image `NAME`: `NAME.disk.sha256` (SHA-256 of the whole disk as the kernel reads it,
`dd` of the attached device), `NAME.udto.sha256` (the same disk through `hdiutil convert -format UDTO`),
`NAME.files.sha256` (SHA-256 of every file of the mounted volume), `NAME.verify.txt`, `NAME.imageinfo.txt`.
`SOURCE.sha256` lists the source tree every image holds (data of `tools/base/data.py` `blob`).

`hdiutil verify` prints "has no checksum" for UDRW and sparse images (their checksum type is none), so the
whole-disk hash is the judge, not verify.

## container-dmg-local, container-dmg-small

Made by `gen.sh` from `fixtures/hfsplus-decmpfs.img`, `fixtures/hfsplus-linux-j.img` and a 16 MiB
`mkfs.hfsplus -J` volume. `DISKS.sha256` of each folder: the SHA-256 of the disk each file must read as.

| File | Layout |
|---|---|
| `udrw.dmg`, `udrw-crc.dmg`, `udrw-gpt.dmg` | UDIF, raw chunk; with CRC-32 checksums; the volume inside a GPT |
| `udzo.dmg`, `udzo-gpt.dmg`, `udzo-rsrc.dmg` | zlib chunks (1 MiB); in a GPT with a block table per partition; the table in a classic resource fork |
| `udbz.dmg` | bzip2 chunks (`bzip2 -9`) |
| `ulfo.dmg` | LZFSE chunks (Apple's `lzfse` tool) |
| `udco.dmg` | ADC chunks (a small encoder in the generator; there is no tool) |
| `gpt.sparsebundle`, `small.sparsebundle` | bundle v2 with 1 MiB bands, v1 with 256 KiB bands |
| `plain.sparseimage`, `gpt.sparseimage` | sparse images, bands in reverse order of the disk |
| `many.sparseimage` | more than 1008 bands in the file: the header is 8192 bytes |

## What macOS said about images this program wrote

The tests write 40 files through the HFS+ and APFS engines into copies of these containers
(`RAWFS_JUDGE_OUT=DIR cargo test --test all mac_made_containers`). `macos-judge-result.txt`
is the output of `macos-judge_dmg.sh` on the APFS ones: a sparse bundle with default and
small bands, a sparse image and a raw dmg were attached by macOS; `fsck_apfs` says
"appears to be OK" for every container and volume, and every file hash matches the one the
program saw. The sparse image growth (header 4096 bytes up to 8192 and 20480 bytes as bands
are added, found with `macos-probe_sparse.sh`) is what `many.sparseimage` copies.
