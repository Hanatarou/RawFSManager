# VHD, VHDX and VDI test images

Disk images of three virtual disk formats, made **once** and stored here as a
`.tar.xz`. Tests only unpack them; nothing in the test suite creates an image.
Every image holds a small ext4 volume (20 MiB) inside a 25,171,968-byte disk
(24 MiB + 6 KiB, the size Virtual PC geometry gives for "24M"), so the disk
size is not a multiple of a block (the last block is partial).

| File | What it is |
|---|---|
| `container-vhd.tar.xz` | All images below, their manifests and disk hashes (0.3 MB packed, about 350 MB unpacked, mostly holes). It unpacks into a `container-vhd/` folder. |
| `MANIFEST.sha256` | SHA-256 of every unpacked file and of the tarball. |
| `gen.sh` | How the images were made (`tools/base/container_vhd_gen.sh`, with `tools/base/container_vhd_gen.py`). Run it only to rebuild the base on purpose. |

## Volumes

Three ext4 volumes made with `mke2fs -d` (`a`, `b`, `c`; different file contents
of 0 bytes to 3 MB, around the 4 KiB block edges, nested folders). After the
volume: junk data on `a` and `c` and zeros on `b`, so a block of the disk is
data in one image and unallocated or explicit zeros in another.
`a.manifest`, `b.manifest` and `c.manifest` list `sha256  /path` of every file;
`a.disk.sha256`, `b.disk.sha256` and `c.disk.sha256` are the SHA-256 of the
whole flattened disk as the judges read it.

## Images

| Image | Layout | Judge |
|---|---|---|
| `a-vhd-dynamic.vhd`, `a-vhd-fixed.vhd` | VHD of volume `a`, 2 MiB blocks (dynamic) | qemu-img (`convert`; a fixed VHD counts its footer as disk in qemu, the disk is compared) |
| `a-vhdx-dynamic.vhdx`, `a-vhdx-fixed.vhdx` | VHDX of `a`, 2 MiB blocks, 1 MiB log | qemu-img (`convert`, `check`) |
| `a-vdi-dynamic.vdi`, `a-vdi-fixed.vdi` | VDI of `a`, 1 MiB blocks | qemu-img (`convert`, `check`) |
| `b-vhd-diff.vhd` | Differencing VHD of `b` over `a-vhd-dynamic.vhd`: Windows relative and absolute locators (`W2ru`, `W2ku`); blocks with only some sectors in the child (bitmap) | libvhdi (`vhdimount`, every sector is in a layer) |
| `b-vhd-diff-macx.vhd`, `b-vhd-diff-named.vhd` | The same with a macOS `MacX` file URL locator, and with no locator (only the name in the header) | libvhdi |
| `c-vhd-diff.vhd` | Differencing VHD of `c` over `b-vhd-diff.vhd` (a chain of three) | libvhdi |
| `b-vhdx-diff.vhdx`, `c-vhdx-diff.vhdx` | Differencing VHDX over `a-vhdx-dynamic.vhdx` and `b-vhdx-diff.vhdx`: fully present, partially present (sector bitmap), not present and explicit zero blocks; parent locator with `parent_linkage`, relative and absolute paths | libvhdi |
| `b-vdi-diff.vdi`, `c-vdi-diff.vdi` | Differencing VDI over `a-vdi-dynamic.vdi` and `b-vdi-diff.vdi`: blocks, free blocks (parent) and zero blocks (`0xFFFFFFFE`) | none exists (qemu-img ignores the parent, VirtualBox is not available): the writer is a separate program (`container_vhd_gen.py`) and the flattened disk is the one of the generator |
| `a-vhd-nofooter.vhd` | `a-vhd-dynamic.vhd` with the footer at the end zeroed (what a cut leaves): readable from the copy at the start | qemu-img |
| `a-vhdx-log.vhdx` | `a-vhdx-dynamic.vhdx` as a crash leaves it: the BAT entry of the last block is "not present" in the file and only in a log entry, which also has a zero descriptor over 8 KiB of another block (`a-vhdx-log.disk.sha256` is the disk after the replay) | qemu-img (`check -r all` replays the log) |

The differencing images look for their parent by the locators, then by the file
name next to the child, so keep the files of a chain in one folder.
