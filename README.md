# Raw FS Manager — Read **and write** Linux filesystems on Windows. No driver. No drive letter.

[![Release](https://img.shields.io/github/v/release/Hanatarou/RawFSManager)](https://github.com/Hanatarou/RawFSManager/releases/latest)
[![Build](https://img.shields.io/github/actions/workflow/status/Hanatarou/RawFSManager/release.yml)](https://github.com/Hanatarou/RawFSManager/actions)
[![Downloads (all releases)](https://img.shields.io/github/downloads/Hanatarou/RawFSManager/total?label=downloads%20%28all%29)](https://github.com/Hanatarou/RawFSManager/releases)
[![Downloads (latest release)](https://img.shields.io/github/downloads/Hanatarou/RawFSManager/latest/total?label=downloads%20%28latest%29)](https://github.com/Hanatarou/RawFSManager/releases/latest)
[![License: MIT](https://img.shields.io/github/license/Hanatarou/RawFSManager)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2B%20x64-blue)
![Language](https://img.shields.io/github/languages/top/Hanatarou/RawFSManager)

## 🤖 A Note on AI Usage

I built this project alone, as a personal project, with substantial help from AI tools — mainly Claude, and also Z.ai. I believe knowledge only survives past us if it's shared, and that's the spirit behind releasing this for free.

I did this on my own time and dime, covering all costs myself, without asking anyone for donations.

Just as I respect opinions against the use of AI, I expect the use of AI here — as a tool that helped me build this project — to be respected in return. Disrespect toward this work, toward me, or toward anyone else involved will not be tolerated.

All AI-generated content is reviewed and validated by me before being committed — I stand behind every decision to include code in this repository, regardless of how it was originally written. This project is still provided as-is, under the MIT license below, with no warranty of any kind.

If you're uncomfortable with AI-assisted code for any reason, you are under no obligation to use, contribute to, or engage with this project. No hard feelings — just move on.

For everyone else: bug reports and PRs are evaluated on their merits (does it work, is it correct), not on how the code was produced.

> A notice about AI is also shown inside the program, in the **About** page.

## ✍️ Read and write, not just read

**Tools that write to Linux volumes on Windows are usually file system drivers; the ones that need no driver usually only read.** Raw FS Manager is one small `.exe` that **reads and writes ext2, ext3, ext4, btrfs, XFS, F2FS, HFS+/HFSX, classic HFS, UFS1/UFS2, APFS and ZFS** (and opens LUKS containers and LVM2 volumes), straight from a physical disk or a disk image. It also **reads, but never writes,** RomFS, ReiserFS 3 and Reiser4. It speaks the on-disk formats itself: nothing to install and no drive letter to manage. If you ask, an experimental view shows a volume as a folder in Explorer (see below).

Reading and writing were tested and retested on every one of these file systems, each against the real checker of its own system and, where a virtual machine can run it, the real kernel (RomFS, ReiserFS 3 and Reiser4 are only read, against images made by `genromfs`, `mkreiserfs` and `mkfs.reiser4`). The full list of what each one does and does not do is in the [changelog](CHANGELOG.md).

| | Reads | Writes | Tested against |
|---|---|---|---|
| ext2 / ext3 / ext4 | ✅ | ✅ (journal: one transaction per change) | `e2fsck -fn`, Linux kernel |
| btrfs | ✅ | ✅ (copy on write, superblocks last) | `btrfs check`, Linux kernel |
| XFS | ✅ V4 and V5 | ✅ V4 and V5, through the XFS log | `xfs_repair -n`, Linux kernel |
| F2FS | ✅ compressed files too | ✅ out of place, one checkpoint per change | `fsck.f2fs`, Linux kernel |
| HFS+ / HFSX | ✅ | ✅ journaled volumes | `fsck.hfsplus`, Linux kernel |
| HFS (Mac OS Standard) | ✅ | ✅ copy on write | `fsck.hfs`, Linux kernel |
| UFS1 / UFS2 | ✅ FreeBSD, NetBSD, OpenBSD, 4.2BSD, both byte orders | ✅ soft-updates order | `fsck_ffs` (FreeBSD and NetBSD), FreeBSD kernel |
| APFS | ✅ snapshots, clones, Fusion | ✅ copy on write, one checkpoint per change | `apfsck`, linux-apfs-rw, Apple's `fsck_apfs` |
| ZFS | ✅ mirror, RAID-Z, encryption | ✅ one txg per change | `zdb`, Linux and FreeBSD OpenZFS |
| RomFS | ✅ | ❌ read only (an image is built whole by `genromfs`) | images made by `genromfs` |
| ReiserFS 3.5 / 3.6 | ✅ journal replayed in memory | ❌ read only | images made by `mkreiserfs` |
| Reiser4 (format40) | ✅ journal applied in memory | ❌ read only | images made by `mkfs.reiser4` |
| LUKS1 / LUKS2 | ✅ | ✅ (the file system inside) | `cryptsetup`, Linux kernel |
| LVM2 (linear, striped, mirror, raid0/1/4/5/6/10, thin, snapshot, cache, writecache, integrity, vdo) | ✅ | ✅ (the data of the file system inside; never LVM metadata) | `lvm2` tools, Linux kernel |

On every file system you can browse, preview (text or hex) and extract; on every one except RomFS, ReiserFS 3 and Reiser4 (read only) you can also import by dragging, create folders, delete, rename and move, make symbolic and hard links, and change permissions, owner, immutable and append-only marks and extended attributes, wherever the format has them.

Writing is opt-in: every volume opens read-only until you turn on the **Write** switch. RomFS, ReiserFS 3 and Reiser4 never take writes: the program says so wherever a write is tried.

## 🖼️ Screenshots

| | |
|---|---|
| ![Start page with the disks listed](screenshots/01-start-page.png) | ![Browsing a volume, light theme](screenshots/02-browse-light.png) |
| ![Browsing a volume, dark theme](screenshots/03-browse-dark.png) | ![Preview panel](screenshots/04-preview.png) |
| ![Properties window](screenshots/05-linux-properties.png) | ![Name conflict window](screenshots/06-name-conflict.png) |
| ![Write switch confirmation](screenshots/07-write-confirmation.png) | ![Key window of an encrypted volume](screenshots/08-key-window.png) |
| ![Volume information window](screenshots/09-volume-info.png) | ![Progress window while extracting](screenshots/10-progress.png) |
| ![Right-click menu in write mode](screenshots/11-context-menu.png) | ![A virtual machine disk opened](screenshots/12-virtual-machine-disk.png) |
| ![A Mac disk with its snapshots](screenshots/13-mac-disk.png) | ![Recovering deleted files](screenshots/14-recover-deleted.png) |
| ![Choosing how to show a volume in Explorer](screenshots/15-explorer-options.png) | ![A volume shown in Windows Explorer](screenshots/15-explorer.png) |

## 🗂️ What each file system gets

Every file system has its own engine and the same care: it reads the whole format, writes it back the way the real system would (RomFS, ReiserFS 3 and Reiser4 are read only), and is tested against that system's own checker during development. A volume that uses a feature the engine does not keep consistent opens read-only and the program says why.

### 🐧 ext2, ext3 and ext4

- **Reads and writes all three,** including block-mapped files (far beyond the direct and indirect ranges), extents, inline data, large folders with their hash-tree index, and volumes with no journal.
- **Modern ext4, not only plain volumes.** `metadata_csum` (with its seed) is recomputed on every write; `bigalloc` (also on a volume that lacks `extents`: the feature is turned on, which the kernel needs to mount it read-write), `meta_bg`, `ea_inode` (turned on when an attribute value needs an inode of its own, up to the kernel's 64 KiB), quota (usage kept in step), `casefold` (ASCII names), `large_dir`, `sparse_super2` and 32/64-bit group descriptors are written too; groups that `mkfs` left uninitialized are initialized when first used.
- **The journal is respected.** A journal left behind by Linux is replayed, and each change is one JBD2 transaction: if the write is interrupted, the volume is as it was before or as it is after, never half way.
- **Multi-mount protection (`mmp`)** is claimed the way the kernel does it, kept alive while the volume is open and released on close, so Windows and Linux never write the same volume at once.
- **fscrypt folders (v1 and v2)** are read and written after you give the key: new files, folders and links come out encrypted with the policy of their folder (AES-256-XTS contents, AES-256-CTS and AES-128-CTS names, the keyed hash of encrypted and casefolded folders), and a file can be changed over any byte range.
- **Not written:** fs-verity sealed files (the format makes them immutable).

### 🌳 btrfs

- **A real copy-on-write writer.** Only the tree blocks that change are written again; the superblocks go last, so an interrupted commit leaves the previous generation intact. Both copies of a DUP block are written.
- **Snapshots, subvolumes, reflinks and hard links stay correct.** Blocks and extents shared with a snapshot keep their references.
- **Compressed files** (zlib, LZO, zstd) can be read, replaced and deleted.
- **All four checksum types** (CRC32C, xxHash, SHA-256, BLAKE2b) are verified on read and written on write; if a copy fails, the other copy is tried.
- **The bookkeeping trees are kept consistent:** extent, checksum, free space and block group trees, plus the counters. Quota is marked for rescan.
- **Several devices** are found by themselves: single, DUP, RAID0, RAID1, RAID10, RAID1C3, RAID1C4, RAID5 and RAID6.
- **Not written:** `extent_tree_v2` and `raid_stripe_tree` volumes (the format is not frozen), fscrypt content (not in the mainline kernel). The RAID5/6 write hole is btrfs's own.

### 🧱 XFS

- **Reads V4 and V5:** every directory form, every attribute form, sparse and unwritten extents, reflink, `finobt`, `rmapbt`, `bigtime` and `nrext64`.
- **Writes V4 and V5 through the XFS log.** Every change is one transaction, so a cut gives the old or the new state, and the kernel's own log recovery agrees. V4 volumes with version 1 inodes are written as the kernel does (the inodes become version 2), and the attribute bits are added with the first attribute.
- **Unfinished logged attribute operations** (ATTRI without ATTRD, parent pointers included) are redone at log recovery in one transaction, as the kernel does.
- **Parent pointers are kept** on volumes made with `parent=1` (created, linked, renamed and deleted with every name), and logs down to a few blocks work (a change too large for the log is refused before anything is written).
- **Reflink copies inside a volume** ("Copy here (reflink)"): the copy shares the data blocks, the refcount and reverse-map btrees stay exact. Existing shared files can be written and deleted.
- **Not written:** V4 volumes with version 1 directories, without the unwritten-extent flag, with the shared-superblock flag or with the old parent bit (the kernel and `xfs_repair` refuse those themselves); volumes where reflink was never enabled (turning it on needs a refcount btree in every allocation group).

### 🌀 F2FS

- **Out-of-place writes with one checkpoint per change,** the way the kernel does it, with 4 KiB and larger block sizes, inline data, `casefold` folders, project quota, ACLs and extended attributes.
- **Compressed files** (LZO, LZO-RLE, LZ4, ZSTD) are read and written.
- **Recovers from an fsync roll-forward** the way the kernel does, and cleans space on demand before a write.
- **fscrypt folders (v1 and v2)** are read and written after you give the key: new files, folders and links come out encrypted with the policy of their folder.
- **Not written:** volumes with the `ro` feature flag. The format addresses blocks with 32 bits (`__le32` in the NAT and in `i_addr`, two values reserved), so a volume cannot have 2^32 blocks or more: 16 TiB with 4 KiB blocks (the only size the Linux kernel mounts), 64 TiB with 16 KiB blocks. That is the format, not a gap; every size below it is written.

### 🍎 HFS+ and HFSX

- **Reads wrappers, hard links, compressed files (decmpfs), resource forks, extended attributes and ACL attributes.**
- **Writes journaled volumes,** keeping the journal and the catalog, extents, attributes and allocation files consistent.
- **Translates POSIX ACLs and macOS access lists both ways** (read, write and execute for users and groups, and folder inheritance).
- **External journal** (journal info block with `kJIJournalOnOtherDeviceMask`): the journal device is found beside the volume, as for an ext4 external journal; the journal is replayed and written through it exactly like the internal one (transaction and commit point reach the journal device before any block goes home).
- **macOS ACLs are shown in full:** deny and audit entries (also of groups) appear as read-only text such as `group:staff deny read` in the permissions window, and setting a POSIX ACL keeps them untouched.
- **Not handled:** content protected by a device class key (the attribute is only preserved). HFS+ has no extended timestamps: dates are 32-bit seconds since 1904 (to 2040) and bit 29 of the volume attributes is not defined by Apple (such a volume stays read only).

### 🖥️ Classic HFS (Mac OS Standard)

- **Reads and writes data and resource forks,** MacRoman names and the extents overflow file; the master directory block is the commit point.
- **The format itself has no** links, owners, modes or ACLs, and stops at 2 GiB per data fork and 65535 allocation blocks.

### 😈 UFS1 and UFS2

- **Reads the FreeBSD, NetBSD and OpenBSD layouts,** little and big endian, UFS1, UFS2 and 4.2BSD.
- **Writes in soft-updates order,** including UFS2 extended attributes, NFSv4 ACLs and gjournal volumes. Big-endian writes are judged by two independent checkers (FreeBSD's and NetBSD's `fsck_ffs`).
- **Old layouts are written too:** 4.2BSD volumes with several cylinders per group and rotational positions, and pre-FreeBSD 5 layouts, keep their `cg_btot`/`cg_b` rotational counters exact on every allocation and free.
- **Volumes with snapshots are written:** a block is copied into every snapshot before it changes, blocks of deleted files go to the snapshots that need them, and removing a snapshot frees what it held.
- **NetBSD WAPBL volumes are replayed and written:** a dirty log is replayed (its unlinked inodes are cleaned in the same ordered sequence), then each change is one WAPBL transaction (NetBSD's `fsck_ffs` is the judge). Logs from 64 KiB up work, as the kernel accepts them; smaller ones are read and replayed only.

### 🍏 APFS

- **Reads checkpoints, snapshots, clones, compressed files (decmpfs), several volumes, case-sensitive and case-insensitive volumes and Fusion drives.**
- **Writes copy on write with one checkpoint per change,** including extended attributes, resource forks, access lists and clone-safe deletion.
- **Keeps the folder statistics macOS maintains** (child count and size, also with a second folder below that keeps its own) exact when files are created, overwritten, deleted, moved and renamed, also when a folder that keeps statistics of its own moves to where they differ and when a file gets names in folders whose statistics differ.
- **Purgeable and pinned files** are read, kept and written the way macOS does (including folders that mark new files, and files pinned to a Fusion tier; macOS itself counts and purges what the program wrote), and **POSIX ACLs and macOS access lists translate both ways**, checked on a real Mac down to who can read, write and execute.
- **Judged by Apple's own `fsck_apfs`,** on volumes made by macOS and changed by the program and on fresh ones; it also rejects a wrong count or size, so the check is real.
- **Encrypted volumes are read and written with their passphrase** (or the personal recovery key) through the key window: keybags, key unwrapping and AES-XTS as macOS makes them with software keys (`diskutil apfs encryptVolume`). New files, attributes and tree nodes are encrypted with the volume key exactly as macOS does it (tweak and crypto id, flags, the crypto state record), one checkpoint per change; the secret and the key stay in memory only. **Sealed system volumes** are read, never written: writes to them are refused, with the reason.
- **Not handled:** writing to sealed volumes, and encrypted volumes whose keys are bound to the hardware of the Mac that made them (Secure Enclave, T2: per-file keys, no single volume key): those are refused with the reason.

### 🧊 ZFS

- **Reads and writes pools** of single disks, mirrors, stripes and RAID-Z1/2/3 (also degraded), with snapshots, clones, many checksums and compressions, quotas and reservations, POSIX ACLs and the intent log (replayed). The tests recount the space of every dataset from the block pointers.
- **Natively encrypted datasets** (AES-128/192/256, CCM and GCM) are read and written with a passphrase or key.
- **Also reads and writes** pools with `draid` (permutation maps, parity groups, distributed spares), RAID-Z expansion, removed devices (indirect mappings), block cloning, deduplication (`fast_dedup` too) and special or dedup vdevs (metadata and small blocks go where the kernel puts them); a finished device rebuild is nothing special. Redacted blocks read as the I/O errors the kernel gives.
- **Interrupted receives and redaction:** datasets with resume fields, redaction bookmarks or a hidden `%recv` child can be snapshotted (when consistent), cloned and destroyed with their `%recv` child, redaction lists and feature counts; the resume state can be read.
- **Not written:** a RAID-Z expansion, device rebuild or device removal that is still running, redacted datasets (the kernel does not own them either) and datasets of an interrupted receive.
- **Datasets** can be created (with properties), snapshotted, cloned and destroyed from the volume context menu; new encryption roots (`encryption=` with `keyformat=` raw, hex or passphrase; the key window asks for the secret), encrypted datasets below an unlocked root, snapshots and destroys of encrypted datasets that are still locked (only block pointers are read), pools with removed devices (remap dead lists), case-insensitive and normalizing datasets (ASCII names; other names need the Unicode 5.0 tables and are refused), long snapshot names, holds with deferred destroy and `$ORIGIN` creation are supported; a non-empty intent log is replayed first. Hard quotas (`quota`, `refquota`, `reservation`, `userquota@`, `groupquota@`, `projectquota@` and the object quotas) are enforced for writes; deleting is always allowed.

### 💽 QCOW2 and VMDK disk images

- **QCOW2** (`.qcow2`, `.qcow`; the `QFI\xfb` signature decides): versions 2 and 3, cluster sizes 512 B to 2 MiB, any refcount width, zero clusters, deflate and zstd compressed clusters, extended L2 entries (subclusters), backing files (chains of at most 16 images, the backing format honoured, raw backing allowed), snapshots (the active image is read) and an external data file. Reads and writes: clusters are allocated with refcounts first, then the data, then the L2 entry, so `qemu-img check` stays clean after every write and after a power cut; shared clusters of snapshots and backing data are copied before they change.
- **A backing file, data file or VMDK parent outside the folder of the image** is opened only after the window shows which file it is and you say yes (remembered while the program runs); without a window to ask, it is refused.
- **Refused with a clear message:** encrypted images (AES or LUKS), the dirty bit (when writing), the corrupt bit, unknown incompatible features, a missing backing file or data file and QCOW version 1.
- **VMDK** (`.vmdk`; open the descriptor, a `-flat`/`-sNNN` extent or a monolithic file): monolithicSparse, monolithicFlat, twoGbMaxExtentSparse and twoGbMaxExtentFlat read and write (grains and the redundant grain table are allocated in a crash-safe order, the CID changes on the first write); differencing disks follow the `parentCID` and `parentFileNameHint` chain (at most 16 images, a changed parent is refused); extents RW, RDONLY, NOACCESS, ZERO, FLAT, SPARSE and offsets; embedded descriptors, a grain directory at the end of the file and sparse headers v1 to v3.
- **VMDK read-only by design:** streamOptimized (grains are compressed and appended, the directory sits at the end), vmfs/vmfsSparse (COWD), seSparse, version 3 sparse extents, and disks with change tracking or an unclean shutdown flag (these open for reading only). Extents are looked up only next to the descriptor, by plain file name.
### 🍎 Apple disk images (DMG, sparse bundle, sparse image)

- **DMG (UDIF)** opens like a disk: the partitions of the image sit at their sector numbers, so the partition table inside (GPT, MBR) and the volumes in it show as on a real disk. Chunks of every kind are read: raw, zero-filled and free (UDRW, UDTO), **zlib** (UDZO), **bzip2** (UDBZ, decoder written for this program, block and stream CRCs checked), **LZFSE** (ULFO) and **ADC** (UDCO). The block table is found in the XML property list or in the old resource fork, the trailer at the end of the file, before appended bytes or at the start (old images).
- **Written in place:** a DMG whose chunks are all raw or zero-filled (UDRW) takes writes; the checksums of the image are marked "none" before the first byte changes, so the image never claims a checksum it no longer has. Writing into a free (zero-filled) area of such an image is refused with the reason, since the format has no room for it.
- **Read-only by design:** compressed images (UDZO, UDBZ, ULFO, UDCO) are one compressed unit per chunk, so a write has nowhere to go: the error says `compressed images (UDZO/UDBZ/ULFO) are read-only; convert to UDRW first`. Encrypted images (`encrcdsa`, `cdsaencr`) are refused with a message naming DMG encryption, and LZMA chunks (ULMO) with a message naming LZMA. Raw images that hdiutil makes with `-format UDRW` or `UDTO` (`.dmg`, `.cdr`) have no container at all and open and write as raw images.
- **Sparse bundle (`.sparsebundle` folder, or its `Info.plist`)** versions 1 and 2: bands that are not there read as zeros, and writes go in place, a band file at a time (a missing band file is made at its full size first, so a power cut leaves the old data or the new). **Sparse image (`.sparseimage`):** the band table and the bands are read, a new band is added at the end of the file and made durable before its table entry is written; when the table is full the file is copied with a longer header and replaced at once.
- **Judged by a real Mac:** whole-disk hashes recorded by `hdiutil` on a macOS runner for UDRW, UDZO, UDBZ, ULFO, UDTO, sparse bundles and sparse images (HFS+ and APFS), and APFS volumes written through a sparse bundle, a sparse image and a raw DMG were attached by macOS and accepted by `fsck_apfs` with every file identical.

### 🧷 Software RAID (mdadm)

- **Assembles Linux md arrays from their members** (disks, partitions or image files found beside the one you open) and shows the array as one volume, with its name, level and how many devices were found. Whatever is inside opens like on any other device: ext2/3/4, btrfs, XFS, F2FS, ..., a LUKS container, or a partition table with one Linux partition.
- **Levels and formats:** linear, RAID0 (also devices of different sizes, both multi-zone layouts), RAID1, RAID4, RAID5 and RAID6 (every layout of the kernel) and RAID10 (near, far and offset copies); superblocks 0.90, 1.0, 1.1 and 1.2, with their data offsets, roles, update counters, bad block lists and write-intent bitmaps.
- **Degraded arrays are read** from what is left (mirrors, parity, the P/Q syndrome of RAID6 with up to two devices gone); members that are too far behind or being rebuilt are left out like the kernel does.
- **Writes** go to every mirror and, for RAID4/5/6, to the stripe as a whole (the touched columns are read, the new data laid over them, P and Q computed again). Writing needs a **healthy** array: nothing missing, clean, equal update counters, a write-intent bitmap with no dirty bits, no rebuild or replacement under way, no bad blocks. Otherwise the volume opens read-only and the volume information says why. Around a write, the region is marked in the write-intent bitmap and the members' superblocks as not in sync, and both marks are taken back once the data is on the medium: after a cut Linux checks those regions (the whole array when it keeps no bitmap) on the next start.
- **Refused, with the reason:** an array that is being reshaped, with a write journal, partial parity logging, a cluster bitmap, multipath, RAID0 of devices of different sizes whose layout was never recorded (the kernel refuses it too), or with too many devices missing.
- **Not covered:** there is no RAID write journal or partial parity log. After a power cut Linux brings the copies or the parity of the marked regions back in step, but the file being written may be incomplete. The file system inside keeps its own journal.

### 🕵️ Forensic images: E01, Ex01, AFF, AFM and AFF4 (read only by design)

- **Opens the disk inside an evidence image** like any other disk: EnCase / FTK / `ewfacquire` **E01** sets (`.E01 .E02 ... .EAA`, SMART `.s01`, EnCase 1 to 6 and linen) and **Ex01** (EnCase 7, EWF2), **AFF** and **AFM** (AFFLIB) and **AFF4** (zip with `container.description`). The signature in the file decides, not the extension; the other segments of a set are found beside the one you open, by their file names, never outside its folder.
- **Compression:** zlib and bzip2 (Ex01), pattern fill, LZMA and zlib pages (AFF), zlib, deflate, snappy, lz4 and stored bevies with maps (AFF4). The checksums are verified: an Adler-32 or CRC that does not match, or a damaged chunk, is an error that names the format, never silent garbage. Chunks are read when needed (fast random access, a bounded cache).
- **Read only by design, never written:** an evidence image is sealed with its hashes and compressed chunks, and changing a byte would break the seal that makes it evidence. A write gives the error "E01: forensic images are read-only" (or AFF, AFF4).
- **Refused with a message:** encrypted images (E01 encryption, AFF encryption, AFF4 encryption) and AFF4 compressions other than the ones above.

### 🔐 LUKS1 and LUKS2

- **Opens the container with a passphrase or key file** and shows the file system inside like any other volume, which can be written.
- **Ciphers and hashes:** AES, Serpent and Twofish (128/192/256-bit keys, 512-bit XTS keys) in XTS, CBC and ECB; SHA-1, SHA-256, SHA-512 and RIPEMD-160 for key slots.
- **Authenticated encryption (dm-integrity):** LUKS2 volumes with `hmac(sha1/sha256/sha512)`, `cmac(aes)`, `poly1305` (ChaCha20-Poly1305) or `aead` (AES-GCM or AES-CCM) integrity are read with every sector's tag checked (a mismatch is a read error, never garbage) and written through the dm-integrity journal.
- **Reencryption in progress:** a volume with a `reencrypt` key slot is read through its old and new segments (checksum, journal, datashift and none resilience); writing is refused until the reencryption is finished.
- **Not opened:** BitLocker, FileVault and VeraCrypt. Whole-disk encryption is LUKS only.

### 📀 RomFS, ReiserFS 3 and Reiser4 (read only)

- **RomFS** (`-rom1fs-`): reads folders, files, hard links, symbolic links, devices, sockets and FIFOs with the permissions the Linux driver gives them. It never writes: an image is built whole by `genromfs`.
- **ReiserFS 3.5 and 3.6:** reads the whole balanced tree (tails, holes, files above 4 GiB), extended attributes and POSIX ACLs kept under `.reiserfs_priv`, and replays the journal in memory like the kernel does at mount (a damaged journal is replayed up to the damage, with a warning). It never writes. A journal on a separate device, or a volume stopped in the middle of `reiserfsck --rebuild-tree`, is refused.
- **Reiser4 (format40):** reads the tree, extents and tails, long directory names and the journal (wandering logs, applied in memory). It never writes. cryptcompress files, ctail items and the crypto and capabilities extensions are refused with the plugin named; the format has no extended attributes or ACLs.

### 🧱 LVM2

- **Lists the logical volumes of a volume group as volumes of the start page** and opens the file system inside each one like any other volume, also over LUKS. The physical volumes can be on disks, partitions or images (it looks beside the first one for the others).
- **Maps** linear, striped, mirror (read from any good leg, written to all legs), raid1, and thin provisioning (thin pools, thin volumes, snapshots and external origins; blocks never written read as zeros). The newest valid copy of the circular metadata area wins.
- **Writes data only, never LVM or dm-thin metadata.** A volume group with a missing or stale physical volume, a raid1 with a failed leg or a thin pool that needs `thin_check` is read-only; a degraded mirror still reads. On a thin volume a write goes only into blocks already mapped to that volume alone; a write that needs a new block or touches a block shared with a snapshot is refused with a clear message (the dm-thin metadata is transactional and there is no `thin_check` here to judge a change).
- **raid0, raid4, raid5, raid6 and raid10 (dm-raid):** every layout (raid5 `la`/`ra`/`ls`/`rs`/`n`, raid6 `zr`/`nr`/`nc`/`ls_6`/`rs_6`/`la_6`/`ra_6`/`n_6`/`0_6`, raid10 near, far and offset copies), the level, layout and chunk taken from the dm-raid superblock of the `_rmeta_` volumes when there is one. A volume with devices missing, failed, out of date or being rebuilt is still read as far as its redundancy goes (one device for raid4/5, two for raid6, a copy for raid10), the data rebuilt from the other devices and P or Q. A raid volume is written (parity and every copy kept right) only when the group is whole and the raid superblocks say it is in sync, with no dirty region in its write-intent bitmap; around a write the region is marked in the write-intent bitmap and the raid superblocks as not in sync, and both marks are taken back once the data is on the medium, so that after a power cut between the data and the parity of a stripe Linux brings them back in step on the next activation. A volume with a conversion or reshape in progress is not opened.
- **Old-style snapshots, `cache`, `writecache` and `integrity` volumes are mapped and written** like the kernel does (dm-snapshot, dm-cache, dm-writecache and dm-integrity, never LVM metadata). A snapshot reads its exception store and the origin, and a write to the snapshot or to its origin first makes the exceptions the kernel would make (a store with no room refuses the write instead of being invalidated); a merging snapshot is read through; a cache reads dirty and clean blocks from the cache volume and writes each block where it stays consistent with the dirty bits and the mapping that are never changed; a writecache reads committed entries and writes a cached block back to the origin before freeing its entry; an integrity volume (dm-integrity under raid images: crc32c, sha1/224/256/384/512, sha3, md5, ripemd160, xxhash64, blake2b/blake2s, crc32, crct10dif, with or without a metadata volume, modes J, D, B and R) checks the tag of every block it reads and writes data and tags through the journal.
- **VDO volumes** (`vdo-pool` and `vdo`) are read through the block map (zero, plain and LZ4 compressed blocks) and written the way dm-vdo does, journal first: the recovery journal, slab journals, reference counts and block map pages are updated in the kernel's order, so a power cut leaves a volume the kernel recovers. New blocks are packed LZ4 fragments where that saves space, discards unmap, and the advisory dedup index is left alone. A volume that was not shut down cleanly (or needs a rebuild) is read as the kernel would recover it, and is recovered by rebuilding its reference counts from the block map when it is opened for writing.
- **Not handled:** LVM inside an LVM volume; dm-integrity in inline mode, with a journal MAC, with a keyed hash or never activated (the tags or the key are not on the disk).

### 💽 VHD, VHDX, VDI and Parallels disk images

- **VHD** (Virtual PC, Hyper-V; `.vhd`): fixed, dynamic and differencing disks, read and written. The signature `conectix` decides, not the extension. The size is the one of the footer (the geometry when it is empty). The footer copy at the start is used when the footer at the end is damaged (a cut) and the footer is put back when the image is opened for writing. A differencing disk finds its parent by the locators (`W2ru` and `W2ku` Windows paths, `MacX` file URLs; absolute or relative, Windows or Unix style), then by the file name next to it, and checks the parent's identifier and time stamp; the sector bitmap says which sectors come from the child, and a chain of parents is followed (at most 16 deep). New blocks go to the end of the file: block and bitmap first, then the table entry, the footer last.
- **VHDX** (Hyper-V; `.vhdx`, `.avhdx`): fixed, dynamic and differencing disks with 512 or 4096-byte logical sectors, read and written. The newest valid header and region table are used, every metadata item is checked, and a parent is found by the locator (relative, absolute or volume path) and checked with `parent_linkage`. A **log left behind** by a crash or a power cut is replayed when the image is opened for writing and applied in memory (the file is not touched) when it is opened for reading. A write puts the payload block at the end of the file (1 MiB aligned) and flushes it, then changes the BAT entry and the sector bitmap through a log entry (log, flush, real place, flush), and updates the headers by the sequence-number protocol. Every checksum is CRC-32C.
- **VDI** (VirtualBox; `.vdi`): dynamic, fixed and differencing images, header 1.1 (and 1.0 and the old layout), read and written. A differencing image finds its parent by the UUID it names, next to the file, in the folder above and in their `Snapshots` folders, and says plainly when the parent is missing. A new block is written, then the count in the header, then the map entry; a cut between the last two is mended when the image is opened for writing.
- **Parallels** (Parallels Desktop; a `.hdd` folder, its `DiskDescriptor.xml` or a lone `.hds`): plain and expanding disks, split into parts and with snapshots, read and written; only the current state is written and the layers under it are never touched. A new cluster is written and flushed before the table points at it, and the image says "in use" while writes are pending. Read only: an image that was left in use, one carrying extra data such as a change-tracking bitmap, and a state that has snapshots built on it. Refused: encrypted disks, and a snapshot layer file opened on its own. Checked against `qemu-img`, libphdi and the disk tool of Parallels Desktop on a Mac, with a cut after every write.
- **What VHD, VHDX and VDI have in common:** reads are fast (the table is kept in memory, sector bitmaps in a small cache) and unallocated areas read as zeros or as the parent's data; the format and variant show in the log (`VHD (dynamic)`, `VHDX (differencing)`, `VDI (fixed)`); a damaged or unsupported file is refused with a message that names the format and the reason, never a crash; no size, count or chain length from the file is trusted before it is checked. Checked against `qemu-img` (reads, writes, `check`, log replay), libvhdi and `e2fsck`, with a cut after every write to the file.
- **A VHD or VHDX parent outside the folder of the image** is opened only after the window shows which file it is and you say yes (remembered while the program runs); without a window to ask, it is refused.
- **Not handled:** undo VDI images, VHDX with a required region or metadata item the program does not know, VHD disk types other than fixed, dynamic and differencing, and writing to a VHDX whose log is unusable (it reads, but the write is refused).

## 🔬 Why the writes deserve some trust

Writing to a disk you care about is only worth anything if it was tested harder than reading. The automated tests do the following, on stored test images and on images created on the spot, for every file system above that writes:

- **Every write was tested against the real checker** of that file system (`e2fsck`, `btrfs check`, `xfs_repair`, `fsck.f2fs`, `fsck.hfsplus`, `fsck.hfs`, `fsck_ffs`, `apfsck` and Apple's `fsck_apfs`, `zdb`, `cryptsetup`), and where the machine allows it the real kernel (Linux or FreeBSD) mounts the result and reads it back.
- **Writes are cut at every point:** the test stops a write at each step and requires that what was on the volume before survives and the checker accepts the result.
- **Random writes, overwrites and deletions** are compared with a model of what the volume must contain, then checked.
- **Corrupted images give errors, never a crash,** and there are tests on very large volumes and on matrices of formatting options for each file system.
- **Nothing writes by accident:** every volume opens read-only, writing needs the **Write** switch and a confirmation (a stronger one for a physical disk), and the log never holds file names.

> [!CAUTION]
> **Passing tests are not a promise: keep a backup, and read the Warning at the end before writing to anything that matters.**

## 🧩 The same way on every file system

(RomFS, ReiserFS 3 and Reiser4 only read, so what follows about writing does not apply to them.)

**Name conflicts.** Renaming or moving onto a name that is taken asks first: *Replace*, *Keep both* (the new one becomes `name (2).ext`), *Skip* or *Cancel* (the default), with a box to do the same for the next conflicts. Replacing is atomic on every format except UFS, where the ordered writes can leave both names after a power cut (`fsck_ffs -p` cleans it). A folder over a folder, a file over a folder, an immutable or append-only destination and a folder moved into itself are refused without asking.

**Encrypted volumes.** LUKS1 and LUKS2 containers, ext4 and F2FS folders with fscrypt (v1 and v2, AES-256-XTS contents and AES-256-CTS names; key in hexadecimal, plus the `e4crypt` passphrase on ext4) and ZFS native encryption (AES-128/192/256 in CCM or GCM; passphrase or key) open after a key window asks for the secret. ZFS encrypted datasets, LUKS volumes and ext4 and F2FS fscrypt folders (once their key is given) can be written. The secret stays in memory only and is erased when the disk is closed. A wrong key changes nothing. APFS encrypted volumes (FileVault, software keys) can be read and written with the passphrase or the personal recovery key.

## 🙏 Inspired by Ext4Fsd, WinBtrfs and DiskInternals Linux Reader

**[Ext4Fsd](https://github.com/bobranten/Ext4Fsd)** and **[WinBtrfs](https://github.com/maharmstone/btrfs)** showed that Windows users want their Linux volumes. They are file system drivers; if you want a volume mounted with a drive letter, use them.

**[DiskInternals Linux Reader](https://www.diskinternals.com/linux-reader/)** is a closed-source freeware reader of Linux partitions for Windows (its writing is a separate product). Many thanks to everyone who built and maintains these three.

Raw FS Manager is an **independent program in Rust** with a different goal: open a disk or an image without installing any driver. No source code from any of them was copied. The project layout follows the standards of my **[Hash Manager](https://github.com/Hanatarou/HashManager)** and **[DriverStore Manager](https://github.com/Hanatarou/DriverStoreManager)**.

## 🎯 At a glance

A small native Windows program (a window) that reads and writes ext2/3/4, btrfs, XFS, F2FS, HFS+, HFS, UFS, APFS and ZFS volumes (and LUKS containers and LVM2 volumes), reads RomFS, ReiserFS 3 and Reiser4 volumes, directly from a physical disk or from a raw disk image. No driver and no drive letter; an experimental view can show a volume in Explorer.

- ✅ One `.exe`, plain Win32, no driver, no installer
- ✅ Disks and their partitions are listed one per row, so you pick the one you want
- ✅ Disk images (raw), including images with several partitions (GPT, and MBR with logical partitions inside an extended one), spanned images and volumes over several devices
- ✅ Linux software RAID (mdadm): linear, RAID0/1/4/5/6/10, superblocks 0.90, 1.0, 1.1 and 1.2, read and written (degraded arrays are read)
- ✅ Browse, preview (text or hex) and extract files and folders to Windows
- ✅ Modification, creation and access dates (where the file system keeps them): sortable columns, Properties, extraction and Explorer
- ✅ Import files, create folders, delete, rename and move, symbolic and hard links
- ✅ Properties window (permissions with boxes and octal, owner by name, immutable and append-only marks, extended attributes), on many entries at once; each file system greys out what it does not keep
- ✅ Edit in place: double click a file (Write on), edit it in its own program and every save goes back into the volume
- ✅ Journals replayed and every change one transaction (ext3/4, XFS, HFS+, ZFS); copy-on-write commits (btrfs, F2FS, HFS, APFS, ZFS)
- ✅ Encrypted volumes after a key window: LUKS, fscrypt, ZFS native encryption
- ✅ LVM2 volume groups: each logical volume is a volume (linear, striped, mirror, raid0/1/4/5/6/10, thin, snapshot, cache, writecache, integrity, vdo)
- ✅ VHD, VHDX and VDI disk images (fixed, dynamic and differencing), read and written; the log of a VHDX that a crash left is replayed, a missing parent says so
- ✅ Parallels disks (`.hdd` folders and `.hds` files: plain, expanding, split, with snapshots), read and written
- ✅ Size of each folder and how many files and folders it holds, counted in the background
- ✅ Recover deleted files on ext2/3/4, btrfs, ZFS, XFS, F2FS, APFS, HFS+/HFSX, UFS1/UFS2 (inode tables, journals and logs, snapshots, older roots, checkpoints and uberblocks, folder and node remnants, free space), read only, into a Windows folder
- ✅ Verify a file (SHA-256) or compare it byte by byte with a file on Windows
- ✅ Create a disk image of a volume, a whole disk or any opened source (works from the start page): progress, cancel without leaving a half file, unreadable sectors retried and zero-filled with a count, SHA-256 and a verify pass, sparse output, optional parts (`.001`, `.002`, … read back as one image)
- ✅ Write mode on a disk locks and dismounts the Windows volumes on the range, and the write question says what else uses the disk or image (mounted Windows volumes, another process, a virtual machine program)
- ✅ Disk image containers: QCOW2, VMDK and DMG/sparse bundle/sparse image (read and written where the format allows), E01/Ex01, AFF and AFF4 evidence images (read only)
- ✅ Search the open volume by name, path, wildcard, regular expression or file contents
- ✅ Show a volume as a folder in Explorer (experimental, off until you ask)
- ✅ Light and dark themes
- ✅ 26 languages, 3 of them right to left (the whole interface is mirrored)

## 🔍 What it does *not* do

Limits that apply to every file system:

- ❌ No drive letter and no driver. An **experimental** "Open in Explorer" shows the open volume as a folder (Cloud Files API, nothing installed; see the changelog), read only or, if you choose it in the start dialog, writing back into the volume; the volume leaves the window while it is shown, an *Explorer views* window lists the views, only one instance of the program can show views at a time, and it is off until you ask
- ❌ No resizing of volumes
- ❌ No repair of damaged volumes
- ❌ No check of use by other computers (a disk shared over a network, or attached to a hypervisor on another host); only this computer is checked
- ❌ BitLocker and VeraCrypt are out of scope (whole-disk encryption is LUKS only); APFS encrypted volumes (FileVault, software keys) are read and written with the passphrase

Limits of one file system (the format does not allow it, or no checker exists to prove the write right) are listed per file system in the [changelog](CHANGELOG.md). In short: ext4 fs-verity sealed files and `bigalloc` with a non-zero first data block; btrfs `extent_tree_v2`, `raid_stripe_tree` and fscrypt; XFS V4 volumes that the kernel itself refuses, and reflinks on volumes made without the reflink feature; F2FS volumes of 2^32 blocks or more (32-bit block addresses); HFS+ content protection and extended timestamps (the format has none); classic HFS above 2 GiB; UFS volumes with damaged rotational tables or snapshot maps; APFS writes to sealed volumes (and to, or reading, volumes whose keys are bound to the Mac's hardware); ZFS anyraid and non-ASCII names in normalizing datasets (the Unicode 5.0 tables); LUKS writes during reencryption or in dm-integrity bitmap, recalculating or inline modes, and the `phmac` and AEGIS integrity ciphers; LVM2 thin blocks that have no data block yet or are shared with a snapshot, and dm-integrity in inline mode, with a journal MAC or keyed hashes (no key on the disk); md RAID arrays being reshaped, with a journal or partial parity log, and RAID0 of unequal devices with no recorded layout; ReiserFS, Reiser4 and RomFS are read only.

An ext4 volume with `mmp` is claimed on open (a wait of about 11 s at the default interval), kept alive while the program is idle and released on close; if another system takes it, the program says so and refuses to write.

## 🗑️ Deleted file recovery

On an ext2, ext3 or ext4 volume (opened read-only or with Write on), the menu command **Recover deleted files...** searches the volume without writing to it and lists what it found: name, folder, size, deletion time, owner and how sure it is. You filter by name, sort by any column, select several entries and choose a Windows folder to copy them into (folders are rebuilt; the progress window can cancel).

- **Inode tables:** freed inodes (deletion time set or no links) of files and folders. Old ext2 and debugfs deletions keep the block pointers, the extents and the size.
- **Journal:** older copies of inode table blocks, folder blocks and bitmaps held in the JBD2 log (an internal or external journal and the fast commit area) give back the inode as it was before Linux emptied it (ext4 zeroes the extents, ext3 the indirect pointers).
- **Folder slack:** the name of an unlinked entry stays in the unused bytes of the previous entry (also in inline-data folders and hash-tree leaves), so names and the parent folder come back, and the path is rebuilt as far as the folders above still exist.
- **Extent remnants:** an emptied extent header whose entries are still there is read and checked against its limits; the size is then estimated and the file says so.
- **Honest states:** *Recoverable* (every block is free and unreferenced), *Partly overwritten* (some blocks now belong to something else; they are left out, read as zeros and the file name gets a "(partial)" mark) and *Metadata only* (name, dates and owner, nothing to copy). Overwritten data is never shown as good.
- Encrypted content is copied as it is on the disk unless the key is loaded; sparse parts stay sparse.

### btrfs and ZFS

The same command works on **btrfs** and **ZFS** volumes. Both file systems write copy on write, so the old state of a deleted file is often still on disk; the search reads it without writing to the volume. Every file is judged block by block, and a block counts only when something proves it (an allocation record still held by a live reference, or a checksum). What cannot be proven is never called recoverable.

| File system | Source | How sure |
|---|---|---|
| btrfs | **Snapshot** (a subvolume made before the deletion) | *Recoverable*, 99%: the extents are still referenced by the snapshot, and a snapshot never changes. |
| btrfs | **Older tree roots** (the four backup roots of the superblock) | *Recoverable*, 96%: every tree block is checked (checksum, address, generation its parent expects); a file extent counts when it is still allocated as it was, or is free and the checksum of the data (crc32c, xxhash, blake2b or sha256, from the current or an old checksum tree) matches. An extent another allocation took is lost; a free extent with no checksum (`nodatacow`) is unchecked, and the file is only *Partly overwritten* (at most 59%). |
| btrfs | **Leftover metadata leaves** (free metadata blocks that still hold inode records) | At most *Partly overwritten*, 59%: a leftover record cannot prove it is the last version of the file, so its data is checked like the older roots but the file is never called recoverable. |
| ZFS | **Snapshot** (files a snapshot holds that the live dataset no longer has) | *Recoverable*, 99%: the snapshot keeps its blocks and each is verified by its block pointer checksum. |
| ZFS | **Older uberblocks** (the ring of the last uberblocks in the four labels of each device, also for datasets and snapshots destroyed since) | *Recoverable*, 90%: the content is as it was in that older transaction group, with every block verified by its checksum, but the file may have been changed after it. A block that fails (reused space) is never returned: the file is *Partly overwritten* with zeros there, or *Metadata only* when nothing reads. |

Compressed data (zlib, lzo, zstd on btrfs; every ZFS compression), inline and embedded data, holes, preallocated space, gang blocks, mirrors, RAID-Z and several devices read through the same readers as browsing. A ZFS encrypted dataset is searched when its key is loaded and skipped (with a warning) while it is locked. Files that exist under another name or folder now (renamed or moved) are not reported.

What the format cannot give: when Linux emptied the inode and no journal copy of it is left, only the name, dates and owner remain, because the block list was erased from the disk. Content whose blocks were reused is gone.

### APFS, HFS+ and UFS

The same command works on APFS, HFS+/HFSX and UFS1/UFS2 volumes. Each engine says in the list window what it searched, and the state of an entry follows one rule everywhere: *Recoverable* only when every byte was checked (the blocks are free now and no live file or other deleted file uses them, and the source proves the size), otherwise *Partly overwritten* or *Metadata only*. How sure each source is:

- **APFS snapshots (surest):** a snapshot is a frozen, checksummed copy of the volume tree, so a file deleted after the snapshot is read from it exactly as it was; its extents cannot be reused while the snapshot exists, so these entries are *Recoverable*. Snapshots made while macOS runs are the only source that a deleted file survives on a busy volume.
- **APFS older checkpoints:** the container keeps a few earlier checkpoints; their volume trees are walked when every node passes its Fletcher-64 checksum. A file is *Recoverable* only when its extents are free now (free in the space manager bitmap, or waiting in its free queue: blocks freed lately stay marked in use in the bitmap until the queue is flushed, which macOS does for the entries older than the last two or three transactions, so a volume detached right after a removal holds the last frees there) and no live file owns them; blocks that something owns now are lost, and a checkpoint cannot show that a freed block was not written and freed again in between (the entry says so).
- **APFS reaper and other checkpoint objects:** on volumes made by macOS after removals the reaper has no entry (it works only on volumes and snapshots being deleted) and the only other checkpoint objects are the space manager and its free queue nodes, so nothing there leads to a deleted file.
- **APFS free space:** tree nodes left in freed blocks and unused bytes of live nodes give names, sizes and extents of other deleted files. They have no age and may mix pieces, so they are at most *Partly overwritten*, never *Recoverable*. Compression (decmpfs types 3, 4, 7, 8, 11, 12), sparse files, clones (shared extents) and cloned inline data are honoured; a locked encrypted volume gives ciphertext or metadata only.
- **HFS+ journal (journaled volumes, surest):** the journal is a circular buffer whose retired transactions are not erased: older copies of catalog, extents overflow and attributes nodes bring back the records of removed files (files of more than eight extents with the rest from the overflow nodes, data and resource forks, decmpfs inline and resource-fork compression, hard links through their iNode, names as the reader decodes them). A file is *Recoverable* only when its blocks are free in the allocation bitmap and no live fork owns them. macOS also moves a removed folder tree into its private folder first; those files come back under that folder's temporary name.
- **HFS+ free nodes and node slack:** records left in free catalog nodes or in the unused part of a node (the Linux driver leaves them; macOS clears them, so an unjournaled macOS volume keeps nothing; the Linux driver also erases the extents overflow records of a file it removes, so such a file is known only by the eight extents of its catalog record and is *Partly overwritten*) have no age and may show an earlier state of a file, so they are at most *Partly overwritten*. When several different copies of one record exist the entry says so.
- **UFS freed inodes:** BSD kernels clear the size, mode and block pointers when a file is removed (seen on FreeBSD 15 and NetBSD 10, UFS1 and UFS2 alike), so a freed inode gives only owner, times and the deletion time (*Metadata only*). Old systems that keep the pointers give the full list, judged against the cylinder group bitmaps (fragment by fragment, indirect blocks included) and every live inode.
- **UFS soft updates journal (`.sujournal`):** the records of added and removed references and of new and freed blocks name the parent folder and the old blocks of each removed file. The size is not in them, so the copy is *Partly overwritten* with the size estimated from the last block, and the bytes that are there are exact (verified free in the bitmaps). UFS1 volumes made with `newfs -O1 -j` behave the same.
- **NetBSD WAPBL log (older transactions):** the log is written round and round and a retired transaction stays until a later one overwrites it. Every intact record is read, not only those a replay would apply: older copies of inode blocks give size and block list (the newest copy that still had them, checked by the inode generation), copies of directory and pointer blocks give names, folders and indirect block lists. Records whose header was overwritten by a newer one are dropped, and since WAPBL restarts the log at its beginning each time it has drained, how much of the history is left depends on how long the later transactions were. A file is *Recoverable* only when its blocks are free in the bitmaps and no live or other deleted file owns them (WAPBL does not log file data); what the log lost leaves *Metadata only*.
- **FreeBSD gjournal journal:** gjournal journals every write, data included. The records of the journal area (journal and record headers, entries pointing at the data) give older copies of inode blocks, directory blocks and file data in the order of the journal chain. A file comes back with name, folder, size and block list, and a block that was reused since is read from its journal copy of before the removal. Only an overwritten journal loses a file.
- **UFS directory slack:** an unlinked entry stays in the unused bytes of the entry before it (NetBSD, OpenBSD and older FreeBSD; FreeBSD 15 clears the entries completely), giving the name, the inode number and the parent folder, also when the entries removed one after another were merged into one length; an entry whose inode number was zeroed is matched through its position in the soft updates journal or in an older copy of the directory block from a WAPBL log or a gjournal journal.

What these formats cannot give: a file whose blocks were reused is gone; the block list and size that BSD, macOS or the Linux hfsplus driver erased with the file cannot be known without a journal or a snapshot; and a macOS runner is not allowed to create APFS snapshots, so snapshot recovery is tested on images made by the Linux apfs driver.

### XFS and F2FS

The same command works on **XFS** (V4 and V5, any AG size and inode size) and **F2FS** volumes. The volume is only read. A block counts as intact only when the filesystem's own free-space records say it is free *and* its owner records show nothing took it; a block that was reused and freed again by something that left no trace cannot be told from an untouched one, which is why no source reaches 100 except the ones that never left the live structures. How sure each source is (the confidence shown in the list):

| Filesystem | Source | What it gives | Confidence |
|---|---|---|---|
| XFS | Unlinked but still open inode (on the AG unlinked list) | The whole inode, intact until the volume is mounted | 100 |
| XFS | Older copy of the inode in the log (V5: every record checked by its CRC; V4: by the log cycle numbers) | Size, kind and extent list as they were, also the block-map (btree) blocks that were only logged | 95 (V4: 85) |
| XFS | Old inode chunks and folder blocks found in free space (V5: proven by CRC and own inode number) | Inodes of freed chunks and names | 90 |
| XFS | Freed inode of a live chunk | Times, owner and the extent records the kernel leaves in the fork; the size and the kind are lost and estimated (the file says so) | 70 |
| XFS | Folder entries: stale names in folder blocks (the tag must equal the entry offset), short-form folders that shrank, logged folder blocks | Name and parent folder; names alone give *Metadata only* | name only |
| F2FS | Orphan list (deleted while open) | The whole inode through the NAT | 100 |
| F2FS | Older checkpoint pack: its NAT and journal | Inodes the volume knew one checkpoint ago, exactly where they were | 95 |
| F2FS | Node blocks in blocks the SIT calls free (newest copy by the checkpoint version in its footer), direct, indirect and double indirect nodes found by node id and owner | The inode with its name, size, times and block list; inline data and inline folders; compressed files (read as the filesystem reads them); encrypted files (copied as ciphertext) | 90 (75 when a data block cannot be confirmed by its segment summary) |
| F2FS | Unlinked folder entries (bit cleared, entry kept; the name hash proves the entry) in live folders and in older copies of folder blocks | Names, and the folder a file was in; names whose inode is lost give *Metadata only* | name only |

F2FS data blocks are *Recoverable* only if the SIT says they are free and the summary (SSA) of the segment still names the same node, slot and node version; a different owner means the block was reused. XFS data blocks are checked against the free-space btrees, the reverse-map and reference-count btrees (when the volume has them; otherwise by walking every live inode), the other deleted files and, on V5, the metadata that may sit in them. Where two deleted files claim one block, the one deleted earlier loses it. *Partly overwritten* and *Metadata only* files never show reused blocks as data. The realtime device of XFS is not searched (its files are listed as *Metadata only* with a note). Free space is read up to 16 GiB.

What the format cannot give: XFS erases the size, the kind and the extent count of a freed inode, so a file whose only trace is a freed inode gets an estimated size, and a file that was created and deleted inside one log window has nothing on disk but the log. F2FS keeps no deletion time (the change time is shown). A file created and deleted before the next checkpoint was never written. On XFS the kernel clears the reflink flag and the refcount of the copy that stays, so a deleted file whose blocks a still-live, older file shares at the same offsets is judged intact and marked shared (confidence minus 5).

## ⭐ Where it tries to be better

Design choices, not a claim that it is better for everyone.

### Safety
- 🔒 **Every volume opens read-only.** Writing needs the **Write** switch and a confirmation (a stronger one for a physical disk).
- ⛓️ **Marked entries:** Linux refuses every other change to an entry marked immutable or append-only; the properties window frees it first, changes it, marks it last and restores the old marks if something fails. With several entries each one is handled by itself, so one failure does not stop the others.
- 🧱 **Every change is one atomic step of the format:** a journal transaction (ext3/4, XFS, HFS+, ZFS) or new blocks and a last switch (btrfs, F2FS, HFS, APFS), so an interrupted write never leaves a volume half way. Released space is not reused before the commit.
- 🔗 The program never accepts a link or junction as its log folder or log and settings files.
- 💾 **Settings are written in two steps** (temporary file, then rename); invalid values are ignored.
- 📝 **The log never holds file or folder names**, paths, volume labels, drive letters or contents.

### Correctness
- ✅ **Checksums are checked on read** wherever the format has them (btrfs, ext4 metadata, XFS V5, F2FS, ZFS, APFS), and written on write.
- 🔍 **Verify** a file (SHA-256 of what is read back) or **compare** it byte by byte with a file on Windows.
- 🐧 **Properties:** boxes, octal and `ls -l` text are the same mode, kept in step both ways; marks explained as inode flags; owner by name from the volume's own `/etc/passwd` and `/etc/group`.
- 🌐 Error texts of the engine are translated; the log keeps what a developer needs.

### Practical
- 🖱️ Drag and drop both ways: files from Explorer onto any part of the window, rows out to Explorer or the desktop, and rows between two running instances of the program (streamed through a pipe, nothing is extracted first), with a progress window you can cancel.
- 👀 Preview as text or hex (F3), log window (F4), light and dark themes.
- 📦 Portable: the log, the settings and the language files live next to the program. The settings file keeps the language, the theme, which panels are open and where the window was; write mode and reading a dirty volume always start off.
- 🌍 26 languages (Arabic, Hebrew and Persian mirror the whole interface).

## 🧪 A cautious first run

1. Run `RawFSManager.exe` from a folder you can write to; it creates `RawFSManager.ini` and `log\` next to itself.
2. Open a **disk image** (a copy) first. Browse, preview, extract: nothing changes while the volume is read-only.
3. Only then turn on **Write**, on a copy, and try one small change.
4. **Unmount the volume on its own system first (also a hibernated or fast-startup one) and keep a backup**, then check it afterwards with the checker of that file system (`e2fsck -f`, `btrfs check`, `xfs_repair -n`, `fsck.f2fs`, `fsck.hfsplus`, `fsck_ffs`, `zdb`...).
5. Physical disks: writing was tested on real physical disks with several file systems, besides the automated tests on disk images; **keep a backup all the same.**

## 📦 Installation

There is no installer. Download the zip from the [releases](https://github.com/Hanatarou/RawFSManager/releases/latest), extract it and run `RawFSManager.exe`.

| Item | Location |
|---|---|
| Log, one file per run (the 30 newest are kept) | `.\log\RawFSManager_<start time>.log` |
| Settings | `.\RawFSManager.ini` |
| Language files (optional; replace the built-in texts) | `.\lang\<code>.toml` |

The program keeps its own files next to itself. Besides what you extract or save yourself, two features write elsewhere:

- **Edit in place** puts the working copy in `%TEMP%\RawFSManager\edit`.
- **Open in Explorer** uses `%USERPROFILE%\RawFSManager` (registered with Windows as a sync root) and, for saved files that could not be written back, `%USERPROFILE%\RawFSManager-unsaved`.

### Requirements

- Windows 10 or later, 64-bit
- Administrator rights only to open a physical disk or volume: the program starts as a normal user; when you press "Allow disk access" or open a disk it explains why and Windows asks once (UAC) to start a helper of the same executable, which opens the disks for this window and ends with it. Images and ordinary files never need it; if it is denied the window stays limited to images

## 🚀 Usage

1. Choose a disk or partition on the start page or in the selector at the top, open an image with the button next to it, or drag an image onto the window.
2. Double click a folder to open it. Click the path to go back.
3. Select an item and extract it. Files and folders can also be dragged: drop them on the list to import (Write on; over a folder row they go into that folder), or drag rows out to copy them to Windows. Ctrl or Shift+click selects several: extract, delete, move, verify and **properties** then act on all of them, while rename, links and compare need a single entry. Let go over empty space of an Explorer folder or of the desktop, the program copies by itself into that folder, with its own progress window (Cancel stops it). Let go over a window of another running instance of the program, the entries go to it through a pipe, straight from one volume to the other, and that instance asks before importing them into the open volume (Write on), into the folder row under the cursor if there is one, or the folder on screen. Over anything else nothing is copied beforehand: the target reads the files from the volume after the drop, so it has to accept virtual files, and the progress window follows what it reads. Over a file or folder icon Explorer decides, as it does for the folders it cannot name (This PC, search results). Files copied out by the program belong to the signed-in user, not to the Administrators group.
4. To write, turn on the **Write** switch and confirm. Every volume opens read-only. **Read dirty volume** lets you read a volume that was not cleanly unmounted.

Right click a file for extract, import, new folder, new symbolic and hard links, rename, **properties**, **edit**, delete, verify and compare. Marked entries show `i` (immutable) or `a` (append-only) after their permissions in the list.

**Create disk image** (the program menu, also on the start page with nothing open) copies a volume, a whole disk, a Windows volume or any file into an image. Pick the source (the open volume, the open source, a disk, a Windows volume or another file), the image file (Windows save dialog), and whether to **verify** (the image is read back and its SHA-256 compared with the one computed from the source during the copy) and whether to **split** it into parts of N MiB (`name.img.001`, `.002`, …; opening the first part reads them as one image, read-only). The copy runs with a progress window (bytes, speed, time left, unreadable sectors, Cancel). The image is written as `.part` files and renamed only when everything succeeded, so a cancel or an error leaves no half file. A block that cannot be read is read again in smaller blocks down to a sector (three tries); a sector that still fails is stored as zeros and counted, and the count and the first offsets are always shown in the status line, the log and a message. Blocks of zeros are not written when the destination file system keeps sparse files (NTFS, ReFS) and are written when it does not. The program refuses to write the image to the disk it is reading, or over its own source file.

**Write mode on a disk.** Before write mode is enabled on a physical disk or partition, every Windows volume that overlaps the range is locked and dismounted (and a volume that is the target is locked on the handle that writes), the handles are held until write mode is turned off or the volume is closed, and the disk handle asks for extended I/O so the last sectors can be reached. If a lock cannot be obtained (files open on it, not Administrator) write mode is refused with the volume named. Only one window of the program can have write mode on a volume (or image) at a time: a second window asking for it is refused with a message and stays read-only (the claim is released when write mode is turned off, the volume is closed or the window ends; it recognises the same disk or image and the same start of the volume, not overlapping ranges opened another way). The write confirmation and the volume information window say what else uses the disk or image: volumes mounted by Windows, another process holding it, or a virtual machine program (a disk file locked by the hypervisor, or a running hypervisor that may have the disk attached).

**Why a volume is not written.** When writing is refused, the message lists every reason that applies to that volume (a volume can have several: not cleanly unmounted, a journal with pending changes, features the writer does not support, missing devices…), and the volume information window (Ctrl+I) shows the same reasons, the journal line and the features that cause them in red, with a note under the list: *Items in red prevent writing to this volume.* A volume that can be written shows nothing in red.

**Edit in place:** with Write on, a double click (or Enter, or right click, Edit) on a file extracts it to a private folder in the Windows temp area, opens it with the program Windows has for it and watches it. Each time the program saves, the new content goes back into the volume over the original, as one change (an error leaves the original as it was), wherever the window is by then. A file that is still being written is waited for. From 512 MB the program asks before extracting, and it refuses (saying how much is missing) when the temp disk has no room for the copy. Closing the volume or the program removes the working copies; if one holds a save that never went back, the program asks before closing and, when closed anyway, keeps that copy and says where it is in the log.

The **properties** window (Alt+Enter) gathers what the file system keeps about an entry, in one place and with one Apply. On a volume that is not open for writing it opens for consultation: the same information, nothing can be changed, and only Close. Each file system shows what it has and greys out the rest: classic HFS has no permissions, owner or append-only mark, only the locked mark (shown as immutable) and the Finder info and resource fork attributes; the other systems offer every part their format stores:

- **Permissions:** read/write/execute boxes for owner, group and others, plus setuid, setgid and sticky. The boxes, the octal number and the `ls -l` text are the same mode and stay in step both ways: click a box and the number changes, type a number and the boxes follow. One shortcut list (files or folders, according to the entry) sets common modes in one click, for example Program 755, Private 600, Group writes 664 or, for folders, Group writes and inherits the group 2775 and Public, only the owner deletes 1777.
- **Owner:** user and group by name, read from `/etc/passwd` and `/etc/group` of the volume (a number can be typed too; a volume without those files takes numbers only).
- **Marks:** immutable (`i`) and append-only (`a`). They are inode flags, apart from the mode, so they do not show in `ls -l`; the line at the bottom of the window says the equivalent commands (`chmod`, `chown`, `chattr`). Linux refuses any other change to a marked entry: when the marks are changed together with other things, the window frees the entry first, applies the rest and marks it last (and gives the old marks back if something fails).
- **Extended attributes:** the list of the entry, with Set and Remove.

**Several entries:** select them (Ctrl or Shift+click) and open the window. The top lists the first five names, "and N more", and how many are files and folders. What the entries share is shown as it is; what differs shows as a box with a dash (and `?` in the `ls -l` text) until you touch it. Only what you touch is applied, to every entry. The shortcut list is off when files and folders are mixed, and extended attributes are changed one entry at a time.

The **…** button has refresh disks, open by path, refresh and close volume, preview, log, appearance, language, help, about and open the log folder.

### Diagnostic log
Each run writes one file, `log\RawFSManager_yyyyMMdd_HHmmss.log`, in a `log` folder next to the executable (UTF-8, one line per event: time, level, message); the 30 newest are kept. It records what helps to diagnose a problem: the program start (administrator or not, language, options), the kind of source opened (physical disk, device or image file), the filesystem type and mode, each operation with its counts and duration, error kinds and faults. It does not record file or folder names, paths, volume labels, drive letters, file contents or coordinates; names and paths found in an error text are replaced by placeholders. A link or junction is never accepted as the log folder or file. The log never stops the program, and if it cannot be written the program says so.

### Keyboard shortcuts

| Key | Action |
|---|---|
| `Ctrl+O` | Open image |
| `Ctrl+L` | Open by path |
| `Ctrl+W` | Close volume |
| `Ctrl+E` | Extract |
| `Ctrl+D` or `Del` | Delete |
| `F2` | Rename or move |
| `Alt+Enter` | Properties |
| `F1` | Help |
| `Enter` | Open the selected folder, or edit the selected file |
| `Backspace` | Go up |
| `Ctrl+I` | Volume information (system, size, mode and why it is read-only, devices, features) |
| `F3` | Preview panel |
| `F4` | Log |
| `F5` | Reload |
| `Esc` | Back |

## 🔧 How it works

- **Disks:** the partition table (GPT/MBR) and the superblocks are read directly. Raw devices are accessed in sector-aligned blocks.
- **Every file system has its own engine** that speaks the on-disk format itself; they share the window, the log and the conflict rules.
- **Journaled formats** (ext3/4, XFS, HFS+, ZFS) put each change in one transaction of the format's own log, and **copy-on-write formats** (btrfs, F2FS, HFS, APFS, ZFS) write new blocks first and switch to them with one last write (superblock, checkpoint, master directory block or uberblock); UFS writes in soft-updates order. A cut at any point leaves the volume as it was or as it will be.
- **Bookkeeping is the real work:** bitmaps, allocation and extent trees, group descriptors, quota, checksums and the rest are updated the way each system's own tools expect, which is why the real checkers accept the result.
- **GUI:** painted with GDI/GDI+. Dependencies: `windows-sys` and `windows` for Windows, and small Rust crates for decompression, checksums, hashes and regular expressions.

## 🌍 Languages

26 languages: English (en-US), Portuguese, Brazil (pt-BR), Portuguese, Portugal (pt-PT), Spanish (es-ES), French (fr-FR), German (de-DE), Italian (it-IT), Dutch (nl-NL), Russian (ru-RU), Ukrainian (uk-UA), Polish (pl-PL), Czech (cs-CZ), Swedish (sv-SE), Turkish (tr-TR), Chinese, Simplified (zh-CN), Chinese, Traditional (zh-TW), Japanese (ja-JP), Korean (ko-KR), Vietnamese (vi-VN), Thai (th-TH), Indonesian (id-ID), Hindi (hi-IN), Bengali (bn-BD), Arabic (ar-SA), Hebrew (he-IL) and Persian (fa-IR).

The program starts in English until a language is chosen (it never reads the language of the system); the language can be changed in the program (**…** menu, Language) and is kept in the settings.

- **Right to left.** Arabic, Hebrew and Persian mirror the whole interface: the panes, the header, the lists and their columns, the scroll bars, the menus, the dialogs and the tips, with the text running from the right. File names, paths and the text of the fields keep their own direction (a path stays `/home/x`). The common dialogs of Windows (open a file, pick a folder) are drawn by Windows in the language of Windows; they are mirrored with the program but their words are not ours.
- **Scripts.** Each language gets a font that has its script (Nirmala UI for Hindi and Bengali, Leelawadee UI for Thai, Malgun Gothic, Microsoft YaHei UI, Microsoft JhengHei UI and Yu Gothic UI for Korean, Simplified Chinese, Traditional Chinese and Japanese, Segoe UI for the rest), and the text is shaped by Windows (joined Arabic, Indic conjuncts, Thai marks). A text that does not fit is cut with an ellipsis only between whole characters, never inside a mark or a surrogate pair, and the whole text shows in a tip.

**All the translations were made by machine (AI) and have not been reviewed by native speakers; they may contain errors.** To correct one without waiting for a release, copy `lang/<code>.toml` (for example `lang/pt-PT.toml`) next to `RawFSManager.exe`, fix the lines you want and keep their keys: the file next to the program replaces the built-in text of that language, key by key (a missing key falls back to English). The same notice is on the About page. Corrections are very welcome as pull requests.

## 🛠️ Build

A current stable Rust (1.95 or later).

```
cargo build --release
cargo build --profile small      # smallest executable; stops on panic
```

The release workflow (`.github/workflows/release.yml`, run when a release is published) uses Rust nightly: it runs the unit tests, builds the `small` profile for `x86_64-pc-windows-msvc` with `build-std` (smallest executable), and attaches to the release a zip (executable and third-party licenses) and the SHA-256 of the executable. `ci.yml` runs the tests on Linux with the checkers of ext2/3/4, btrfs, XFS and F2FS; checks that need other tools are skipped there.

The icon, version information and manifest are compiled from `app.rc` by `build.rs` (the `embed-resource` crate: `rc.exe` from Visual Studio or the Windows SDK, or `windres`). The manifest asks for the invoker's own level (the elevated helper is started on demand), so the build stops if no resource compiler is found; `RAWFS_SKIP_RESOURCES=1` skips it for checks.

### Tests

```
cargo test --release
```

The test images are small and stored in `fixtures/<family>/*.tar.xz`; the tests unpack them by themselves. The checks against each file system's own tools need those tools (`e2fsprogs`, `btrfs-progs`, `xfsprogs`, `f2fs-tools` and so on, on Linux): a check whose tool or image is missing is skipped, unless `RAWFS_REQUIRE_TOOLS=1` or `RAWFS_REQUIRE_FIXTURES=1` is set, which makes it fail. The scripts in `tools/` show how the images were made.

`tools/suite.sh` (Linux, as root) runs the whole strict suite, the kernel and checker judges included; a step that passed is not repeated while the sources stay the same. On GitHub it is the `Strict suite` workflow, started by hand.

The test images are stored in `fixtures/`; nothing needs to recreate them. Their recipes write to `target/images` (or `$RAWFS_FIXTURES_OUT`), never over the stored ones. `tools/recipes.sh LANE` runs them by kind of machine, and the `Test images` workflow on GitHub, started by hand, runs every lane at once.

Passing tests do not replace trying the program on a copy of your own data.

### Third-party material

The executable includes open source Rust crates; their licenses are in [THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt). Some test data comes from other projects and keeps its own license, described beside it (for example `fixtures/apfs-mac/`, from dissect.apfs, AGPL-3.0); it is not part of the program.

## ⚠️ Warning

> [!CAUTION]
> **Writing is powerful, so treat it with care. It was tested and retested on disk images (automated tests, real checkers and virtual machines with real kernels) and on real physical disks with several file systems, but as with any tool that writes to a disk, a bug could damage a volume. Before writing: have a backup, make sure the volume is not mounted anywhere (including a hibernated or fast-startup system), and afterwards check it with the checker of that file system on Linux.**

## 📚 Additional Info

- **Ext4Fsd (inspiration):** https://github.com/bobranten/Ext4Fsd
- **WinBtrfs (inspiration):** https://github.com/maharmstone/btrfs
- **DiskInternals Linux Reader (inspiration):** https://www.diskinternals.com/linux-reader/
- **Author:** Bruno Eduardo, https://github.com/Hanatarou
- **License:** MIT. Copyright (c) 2026 Bruno Eduardo.
