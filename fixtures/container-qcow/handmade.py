#!/usr/bin/env python3
"""VMDK files that qemu-img cannot make: written byte by byte from the
format descriptions (and then read back by qemu-img where it can read them).

usage: handmade.py OUTDIR T0RAW

  v-vmfs                      createType vmfs: one VMFS extent (plain data file)
  v-flat-offset               FLAT extent that starts 1 MiB into its file
  v-mixed                     FLAT + FLAT + ZERO extents (qemu-img ignores ZERO lines)
  v-rdonly                    RDONLY extent
  v-noaccess                  a FLAT extent, then a NOACCESS one
  v-vmfssparse (+ -delta)     ESX redo log (COWD, VMFSSPARSE)
  v-sesparse (+ -delta)       seSparse
  v-stream-end                streamOptimized with the directory at the end (VMware style)
  v-paths / v-escape          extent names with paths in them
  v-cbt                       a disk with a change tracking file
"""
import struct
import sys
import zlib

out, t0 = sys.argv[1], sys.argv[2]
raw = open(t0, "rb").read()
SECTORS = len(raw) // 512


def descriptor(create_type, extents, cid="fffffffe", parent="ffffffff", extra=""):
    lines = [
        "# Disk DescriptorFile",
        "version=1",
        'encoding="UTF-8"',
        "CID=" + cid,
        "parentCID=" + parent,
        'createType="%s"' % create_type,
        "",
        "# Extent description",
    ] + extents + [
        "",
        "# The Disk Data Base",
        "#DDB",
        "",
        'ddb.virtualHWVersion = "4"',
        'ddb.geometry.cylinders = "32"',
        'ddb.geometry.heads = "16"',
        'ddb.geometry.sectors = "63"',
        'ddb.adapterType = "ide"',
    ]
    if extra:
        lines.insert(7, extra)
    return ("\n".join(lines) + "\n").encode()


def put(name, data):
    with open(out + "/" + name, "wb") as f:
        f.write(data)


# --- flat variants
put("v-vmfs-flat.vmdk", raw)
put("v-vmfs.vmdk", descriptor("vmfs", ['RW %d VMFS "v-vmfs-flat.vmdk"' % SECTORS]))

put("v-flat-offset-flat.vmdk", b"\xa5" * (1 << 20) + raw)
put("v-flat-offset.vmdk", descriptor("monolithicFlat", ['RW %d FLAT "v-flat-offset-flat.vmdk" 2048' % SECTORS]))

cut = 10 << 20
put("v-mixed-a.vmdk", raw[:cut])
put("v-mixed-b.vmdk", raw[cut:])
put("v-mixed.vmdk", descriptor("monolithicFlat", [
    'RW %d FLAT "v-mixed-a.vmdk" 0' % (cut // 512),
    'RW %d FLAT "v-mixed-b.vmdk" 0' % ((len(raw) - cut) // 512),
    "RW 8192 ZERO",
]))

put("v-rdonly-flat.vmdk", raw)
put("v-rdonly.vmdk", descriptor("monolithicFlat", ['RDONLY %d FLAT "v-rdonly-flat.vmdk" 0' % SECTORS]))

put("v-noaccess-flat.vmdk", raw)
put("v-noaccess.vmdk", descriptor("monolithicFlat", [
    'RW %d FLAT "v-noaccess-flat.vmdk" 0' % SECTORS,
    'NOACCESS 8192 FLAT "v-noaccess-gone.vmdk" 0',
]))

put("v-paths-flat.vmdk", raw)
put("v-paths.vmdk", descriptor("monolithicFlat", ['RW %d FLAT "/some/where/else/v-paths-flat.vmdk" 0' % SECTORS]))
put("v-escape.vmdk", descriptor("monolithicFlat", ['RW %d FLAT "../../t0.raw" 0' % SECTORS]))

put("v-cbt-flat.vmdk", raw)
put("v-cbt-ctk.vmdk", b"\0" * 512)
put("v-cbt.vmdk", descriptor("monolithicFlat", ['RW %d FLAT "v-cbt-flat.vmdk" 0' % SECTORS],
                             extra='changeTrackPath="v-cbt-ctk.vmdk"'))

# --- ESX redo log (COWD): 64 KiB grains, one grain table of 4096 entries
GRAIN = 128  # sectors
gb = GRAIN * 512
grains = [i for i in range(len(raw) // gb) if any(raw[i * gb:(i + 1) * gb])]
l1_sector, l2_sector = 4, 8
l2 = bytearray(4096 * 4)
data_start = l2_sector + 4096 * 4 // 512
body = bytearray()
for n, g in enumerate(grains):
    struct.pack_into("<I", l2, g * 4, data_start + n * GRAIN)
    body += raw[g * gb:(g + 1) * gb]
hdr = b"COWD" + struct.pack("<IIIIIIIIII", 1, 3, SECTORS, GRAIN, l1_sector, 1,
                            data_start + len(grains) * GRAIN, 0, 0, 0)
head = bytearray(hdr.ljust(l1_sector * 512, b"\0"))
head += struct.pack("<I", l2_sector).ljust(512 * (l2_sector - l1_sector), b"\0")
put("v-vmfssparse-delta.vmdk", bytes(head) + bytes(l2) + bytes(body))
put("v-vmfssparse.vmdk", descriptor("vmfsSparse", ['RW %d VMFSSPARSE "v-vmfssparse-delta.vmdk"' % SECTORS]))

# --- seSparse: 4 KiB grains, tables of 4096 u64 entries (64 sectors each)
G = 8
gsz = G * 512
n_grains = len(raw) // gsz
used = [i for i in range(n_grains) if any(raw[i * gsz:(i + 1) * gsz])]
zero_grains = [i for i in range(n_grains) if i not in set(used)][::7]  # some read as zero grains
gd_sector, gt_sector, grains_sector = 2, 3, 128
gt = bytearray(4096 * 8)
body = bytearray()
for n, g in enumerate(used):
    e = 0x3000000000000000 | ((n & 0xfff) << 48) | (n >> 12)
    struct.pack_into("<Q", gt, g * 8, e)
    body += raw[g * gsz:(g + 1) * gsz]
for g in zero_grains:
    struct.pack_into("<Q", gt, g * 8, 0x2000000000000000)
const = struct.pack("<QQQQQQQQQQ", 0xcafebabe, 0x0000000200000001, SECTORS, G, 64, 0, 0, 0, 0, 0)
const += struct.pack("<QQQQQQQQQQQQQQ",
                     1, 1,            # volatile header: sector 1, 1 sector
                     0, 0,            # journal header
                     0, 0,            # journal
                     gd_sector, 1,    # grain directory
                     gt_sector, 64,   # grain tables
                     0, 0,            # free bitmap
                     0, 0,            # backmap
                     ) + struct.pack("<QQ", grains_sector, len(used) * G)
const = const.ljust(512, b"\0")
vol = struct.pack("<QQQQ", 0xcafecafe, 0, 1, 0).ljust(512, b"\0")
gd = struct.pack("<Q", 0x1000000000000000).ljust(512, b"\0")
file = bytearray(const + vol + gd)
file += bytes(gt)
file = file.ljust(grains_sector * 512, b"\0") + body
put("v-sesparse-delta.vmdk", bytes(file))
put("v-sesparse.vmdk", descriptor("seSparse", ['RW %d SESPARSE "v-sesparse-delta.vmdk"' % SECTORS]))

# --- streamOptimized, VMware style: grains with markers, directory at the end
DESC = descriptor("streamOptimized", ['RW %d SPARSE "v-stream-end.vmdk"' % SECTORS])
overhead = 128
body = bytearray()
gt = [0] * 512
n_gr = len(raw) // gb
for g in range(n_gr):
    chunk = raw[g * gb:(g + 1) * gb]
    if not any(chunk):
        continue
    sector = overhead + len(body) // 512
    gt[g] = sector
    comp = zlib.compress(chunk, 6)
    el = struct.pack("<QI", g * GRAIN, len(comp)) + comp
    body += el.ljust((len(el) + 511) // 512 * 512, b"\0")


def marker(val, size, typ):
    return struct.pack("<QII", val, size, typ).ljust(512, b"\0")


tail = bytearray()
gt_sector_pos = overhead + (len(body) + 512) // 512
tail += marker(4, 0, 1)
gt_bytes = struct.pack("<512I", *gt)
tail += gt_bytes
gd_pos = overhead + (len(body) + len(tail) + 512) // 512
tail += marker(1, 0, 2)
tail += struct.pack("<I", gt_sector_pos).ljust(512, b"\0")


def header(gd_off):
    h = b"KDMV" + struct.pack("<IIQQQQIQQQ", 3, 0x30001, SECTORS, GRAIN, 1, 20, 512, 0, gd_off, overhead)
    h += b"\0" + b"\n \r\n" + struct.pack("<H", 1)
    return h.ljust(512, b"\0")


tail += marker(1, 0, 3)
tail += header(gd_pos)
tail += marker(0, 0, 0)
first = header(0xFFFFFFFFFFFFFFFF) + DESC.ljust(20 * 512, b"\0")
first = first.ljust(overhead * 512, b"\0")
put("v-stream-end.vmdk", bytes(first) + bytes(body) + bytes(tail))
