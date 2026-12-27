# Encrypted volume test images

Volumes with encryption for the read-only key tests: fscrypt on ext4 and F2FS,
and native ZFS encryption. They are made **once** by the Linux kernel's own
encryption (`tools/make_crypt_fixtures_linux.sh`, `make_crypt_pw_linux.sh` and
`make_crypt_zfs_linux.sh`) and stored here as a `.tar.xz`. Tests only unpack
them; nothing in the test suite creates an image.

| File | What it is |
|---|---|
| `crypt-images.tar.xz` | The four images and their manifests (about 36 MB packed, 600 MB unpacked). It unpacks into a `crypt/` folder. The content is ciphertext, so it does not compress further. |
| `crypt-images-cf.tar.xz` | Two kernel-made images with **encrypted and casefolded** folders (ext4 and F2FS, fscrypt v2): names in several scripts and case forms, names that are not valid text, long names, and folders of 600 and 3000 entries. Made by `tools/make_crypt_cf_fixture.py` / `make_crypt_cf_linux.sh`. They show the keyed name hashes (SipHash) the kernel stores. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |

## Images

| Image | Size | Volume |
|---|---|---|
| `ext4-crypt.img` | 64 MiB | ext4 with `encrypt`, 4 KiB blocks. fscrypt v2 policies set with raw keys. |
| `ext4-crypt-pw.img` | 16 MiB | ext4 with `encrypt`, a folder keyed from a passphrase (`ext4-crypt-pw.desc` has the key descriptor). |
| `f2fs-crypt.img` | 128 MiB | F2FS with `encrypt`, fscrypt policies set with raw keys. |
| `zfs-enc.img` | 384 MiB | ZFS pool with encrypted datasets; `zfs-enc.keys` has the keys. |

The `.manifest` files list what the kernel saw after unlocking each volume
(`ext4-crypt.manifest`, `f2fs-crypt.manifest`, and the `enc-*.manifest` files for
the ZFS datasets: passphrase, hex key, raw key, key id, and so on). The tests
open the volume with the key, read it, and compare with the manifest.

## Not here

`ext4-crypt-1k`, `ext4-crypt-ino` and `f2fs-crypt-ino` (1 KiB blocks and the
`stable_inodes` feature) are not part of this base; their tests skip themselves.

## Checking by hand on Windows

1. Unpack: `tar -xJf crypt-images.tar.xz`. It needs about 600 MB of free space.
2. Open an image in RawFSManager. The key dialog appears for a locked volume; use the keys and passphrases in the `.keys` and `.desc` files.
3. Compare the listing with the manifest. Encrypted volumes are read-only.

## Extra images (`crypt-images-more.tar.xz`)
ext4-crypt-1k, ext4-crypt-ino, f2fs-crypt-ino (kernel fscrypt, `tools/make_crypt_fixtures_linux.sh`). Not compressible: about 19 MB.
