# container-forensic fixtures

Forensic image containers (E01, Ex01, AFF, AFM, AFF4) holding the same
6 MiB ext4 disk (`raw.img`, files listed in `files.sha256`). Made once by
`gen.sh`, stored in `container-forensic.tar.xz`; `MANIFEST.sha256` has the hash
of every file and of the tarball. `disks.sha256` is the SHA-256 of the disk each
image must read back as (the ext4 disk, the dense disk for the `dense` files, or
the disk of `aff4-symbolic-zlib`).

| Files | Made by | Judge |
|---|---|---|
| `e01-encase{2,4,5,6-*,7}`, `e01-ftk`, `e01-linen6`, `e01-ewf`, `e01-ewfx`, `e01-smart*` (also segment sets) | ewfacquire (libewf 20140814) | ewfverify, ewfexport |
| `ex01-dense-{deflate,none,seg}` (non-ext4 dense disk) | ewfacquire, libewf 20240506 built from source (Ubuntu's 2014 build cannot write Ex01) | ewfverify, ewfexport |
| `ex01-deflate`, `ex01-none` (ext4 disk, pattern-fill chunks) | the same, as libewf wrote them | none (see below) |
| `ex01-spec` | `tools/ewf2_pattern_spec.py` over `ex01-deflate` | ewfverify, ewfexport |
| `ex01-dense-bzip2` | `tools/ewf2_bzip2.py` over `ex01-dense-none` | every chunk decoded back with Python's bz2 (libewf has no bzip2) |
| `aff-*` , `aff-meta.afm` + `aff-meta.000` | affconvert (afflib 3.7.20): zlib, LZMA, uncompressed, 64 KiB to 16 MiB pages, AFM | affcat |
| `aff-encrypted.aff` | `affcrypto -e` (passphrase `fixturepw`) | `affcrypto -p` |
| `aff4-map-*`, `aff4-gaps-zlib`, `aff4-direct-*` | `tools/make_aff4_fixtures.py` (zlib, deflate, snappy, lz4, stored, ZIP64, map with and without gaps, a bare image stream) | pyaff4 0.34 for zlib/snappy/stored/ZIP64 (not for lz4, deflate or the bare stream: pyaff4 cannot read them) |
| `aff4-symbolic-zlib` (its own 40 MiB disk) | `tools/make_aff4_fixtures.py`: stored data between ranges of Zero, repeated bytes, UnknownData and UnreadableData | pyaff4 |
| `aff4-imager-snappy` | `aff4imager` of c-aff4 (snappy, addresses relative to `@base`) | every chunk decoded back with python-snappy |

Notes:

- libewf 20240506 writes a pattern-fill chunk (an empty block) as flags 5, size
  8 and an offset pointing at 8 pattern bytes, while its own reader and the EWF2
  specification keep the pattern in the offset field with size 0, so libewf
  cannot verify its own pattern-bearing files. Both layouts are read; `ex01-spec`
  is the specification layout.
- `affcrypto -e` overwrites the 8 byte file header; `gen.sh` puts it back.
- pyaff4 needs `--no-deps` plus snappy, lz4 and a stub for `CryptoPlus`.
- c-aff4 needs small source fixes to build with current spdlog and fmt, and
  writes inputs under 10 MB as one zip member: for `aff4-imager-snappy` that
  limit in `aff4/aff4_imager_utils.cc` was lowered to 1 byte.
- To make them again: build libewf 20240506 (`./configure --prefix=...`), set
  `EWF2_BIN`, `LD_LIBRARY_PATH` and `AFF4IMAGER` and run `fixtures/container-forensic/gen.sh`
  from the repository (it needs ewf-tools, afflib-tools, e2fsprogs, python3 with
  pyaff4).
