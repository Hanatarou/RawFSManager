# LUKS fixtures

Made on the host by `tools/make_luks_fixtures.sh` (cryptsetup, mkfs.ext4, python `cryptography`).
Passphrase: `correct horse battery`. Each image is a LUKS container with a 1 MiB ext4 volume
inside (`/a.bin`, 300000 random bytes; `/sub/b.txt`). `EXPECT`: name, cipher, sector size, sha256 of `/a.bin`.

| image | container | key derivation | cipher | sector |
|---|---|---|---|---|
| `l1-xts-sha256` | LUKS1 | PBKDF2-SHA256 | aes-xts-plain64, 512-bit key | 512 |
| `l1-cbc-essiv-sha1` | LUKS1 | PBKDF2-SHA1 | aes-cbc-essiv:sha256 | 512 |
| `l2-argon2id-xts` | LUKS2 | Argon2id (16 MiB, 2 lanes) | aes-xts-plain64 | 512 |
| `l2-argon2i-4k` | LUKS2 | Argon2i (16 MiB) | aes-xts-plain64 | 4096 |
| `l2-pbkdf2-cbc-plain64` | LUKS2 | PBKDF2-SHA256 | aes-cbc-plain64 | 512 |

- `luks-btrfs-{0,1}.img.gz` + `luks-btrfs.manifest`: btrfs raid1 de 2 dispositivos, cada um num LUKS2 próprio (senha `correct horse battery`), gerado por `tools/make_luks_btrfs_multi.sh`.
- `luks-zfs-{0,1}.img.gz` + `luks-zfs.manifest`: espelho ZFS de 2 dispositivos (feito na VM por `tools/make_luks_zfs_linux.sh`), cada membro num LUKS2 próprio (`tools/luks_wrap.sh`, mesma senha). O kernel da VM não destrava keyslots (cripto de usuário), por isso a camada LUKS é posta no host.
