#!/usr/bin/env python3
"""Test helper: wraps a raw disk image into Apple disk image containers.

It is not part of the program. It writes UDIF images (raw, zlib, bzip2,
LZFSE, ADC chunks; XML or resource fork table), a sparse image and a sparse bundle, from one raw image, so the
container reader can be judged against bytes it knows:

    make_dmg_local.py RAW.img [OUTDIR [BIGGER.img]]

OUTDIR defaults to $RAWFS_FIXTURES_OUT/container-dmg (target/images when
unset) and may not be under fixtures/. The images are built side by side.

The compressors are the real tools: python's zlib, the `bzip2` command and
Apple's `lzfse` command (LZFSE=path); ADC has no tool, a small encoder here.
BIGGER.img (optional) becomes `many.sparseimage` (more than 1008 bands).
`DISKS.sha256` in OUTDIR holds the SHA-256 of the whole disk every image must
read as. The data fork checksums are real CRC-32 values, so the reader's
"clear the checksums before the first write" has something to clear.
"""
import base64
import hashlib
import os
import struct
import subprocess
import sys
import zlib
from concurrent.futures import ProcessPoolExecutor

SECTOR = 512
CHUNK = 2048  # sectors, 1 MiB
LZFSE = os.environ.get("LZFSE", "lzfse")


def be32(v):
    return struct.pack(">I", v)


def be64(v):
    return struct.pack(">Q", v)


def adc_encode(data):  # data: bytes
    """A greedy ADC encoder: literal runs, 2-byte and 3-byte copies."""
    out = bytearray()
    lit = bytearray()
    last = {}
    i = 0
    n = len(data)

    def flush():
        while lit:
            part = lit[:128]
            del lit[:128]
            out.append(0x80 | (len(part) - 1))
            out.extend(part)

    while i < n:
        best_len, best_dist = 0, 0
        if i + 3 <= n:
            j = last.get(data[i:i + 3])
            if j is not None and i - j <= 65536:
                # length of the common prefix (at most 67), without a byte loop
                m = min(67, n - i)
                x = int.from_bytes(data[j:j + m], "big") ^ int.from_bytes(data[i:i + m], "big")
                k = m - (x.bit_length() + 7) // 8
                best_len, best_dist = k, i - j
        short = 3 <= best_len <= 18 and best_dist <= 1024
        if best_len >= 4 or short:
            flush()
            d = best_dist - 1
            if short:
                out.append(((best_len - 3) << 2) | (d >> 8))
                out.append(d & 255)
            else:
                out.append(0x40 | (best_len - 4))
                out += struct.pack(">H", d)
            adv = best_len
        else:
            lit.append(data[i])
            adv = 1
        for t in range(i, min(i + adv, n - 2)):
            last[data[t:t + 3]] = t
        i += adv
    flush()
    return bytes(out)


def pack(kind, data):
    if kind == "zlib":
        return 0x80000005, zlib.compress(data, 9)
    if kind == "bzip2":
        return 0x80000006, subprocess.run(["bzip2", "-9", "-c"], input=data, capture_output=True, check=True).stdout
    if kind == "lzfse":
        tmp = "/tmp/dmg-lzfse-%d" % os.getpid()
        open(tmp, "wb").write(data)
        subprocess.run([LZFSE, "-encode", "-i", tmp, "-o", tmp + ".z"], check=True)
        r = open(tmp + ".z", "rb").read()
        os.remove(tmp)
        os.remove(tmp + ".z")
        return 0x80000007, r
    if kind == "adc":
        return 0x80000004, adc_encode(data)
    raise ValueError(kind)


def crc_be(data, start=0):
    return zlib.crc32(data, start) & 0xFFFFFFFF


def checksum_field(crc):
    # type (2 = CRC32), size in bits, then 32 words
    return be32(2) + be32(32) + be32(crc) + b"\0" * 124


NO_CHECKSUM = b"\0" * 136


def mish(first, total, entries, data_start, crc):
    """entries: (type, sector, count, offset, length)"""
    m = bytearray(b"mish" + be32(1) + be64(first) + be64(total) + be64(data_start))
    m += be32(2048 * 512 // 512) + be32(0) + b"\0" * 24
    m += checksum_field(crc) if crc is not None else NO_CHECKSUM
    m += be32(len(entries))
    for t, sector, count, off, ln in entries:
        m += be32(t) + be32(0) + be64(sector) + be64(count) + be64(off) + be64(ln)
    return bytes(m)


def build_dmg(disk, parts, kind, crc, layout="xml"):
    """parts: [(name, first sector, sectors)] covering what must be stored
    (everything else reads as zeros). kind: raw | zlib | bzip2 | lzfse | adc."""
    fork = bytearray()
    tables = []
    crcs = bytearray()
    for name, first, count in parts:
        raw = disk[first * SECTOR:(first + count) * SECTOR]
        entries = []
        if kind == "raw":
            entries.append((1, 0, count, len(fork), len(raw)))
            fork += raw
        else:
            for s in range(0, count, CHUNK):
                c = min(CHUNK, count - s)
                piece = raw[s * SECTOR:(s + c) * SECTOR]
                if not any(piece):
                    entries.append((2 if name.startswith("Apple_Free") else 0, s, c, len(fork), 0))
                    continue
                t, z = pack(kind, piece)
                if len(z) >= len(piece):
                    t, z = 1, piece
                entries.append((t, s, c, len(fork), len(z)))
                fork += z
        entries.append((0xFFFFFFFF, count, 0, len(fork), 0))
        pcrc = crc_be(raw) if crc else None
        if crc:
            crcs += be32(pcrc)
        tables.append((name, mish(first, count, entries, 0, pcrc)))
    total = max(first + count for _, first, count in parts)
    k = bytearray(512)
    k[0:4] = b"koly"
    k[4:8] = be32(4)
    k[8:12] = be32(512)
    k[12:16] = be32(1)
    k[24:32] = be64(0)
    k[32:40] = be64(len(fork))
    k[56:60] = be32(1)
    k[60:64] = be32(1)
    k[64:80] = hashlib.md5(b"rawfs").digest()
    if crc:
        k[80:216] = checksum_field(crc_be(bytes(fork)))
        k[352:488] = checksum_field(crc_be(bytes(crcs)))
    k[488:492] = be32(1)
    k[492:500] = be64(total)
    body = bytearray(fork)
    if layout == "xml":
        xml = ['<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
               '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0">\n<dict>\n'
               '\t<key>resource-fork</key>\n\t<dict>\n\t\t<key>blkx</key>\n\t\t<array>\n']
        for i, (name, t) in enumerate(tables):
            b64 = base64.b64encode(t).decode()
            lines = "\n".join("\t\t\t\t" + b64[j:j + 64] for j in range(0, len(b64), 64))
            xml.append('\t\t\t<dict>\n\t\t\t\t<key>Attributes</key>\n\t\t\t\t<string>0x0050</string>\n'
                       '\t\t\t\t<key>Data</key>\n\t\t\t\t<data>\n%s\n\t\t\t\t</data>\n'
                       '\t\t\t\t<key>ID</key>\n\t\t\t\t<string>%d</string>\n'
                       '\t\t\t\t<key>Name</key>\n\t\t\t\t<string>%s (%d)</string>\n\t\t\t</dict>\n' % (lines, i - 1, name, i))
        xml.append('\t\t</array>\n\t</dict>\n</dict>\n</plist>\n')
        xml = "".join(xml).encode()
        k[216:224] = be64(len(body))
        k[224:232] = be64(len(xml))
        body += xml
    else:
        # A classic resource fork with one `blkx` resource per partition.
        data = b"".join(be32(len(t)) + t for _, t in tables)
        refs = b""
        pos = 0
        for i, (_, t) in enumerate(tables):
            refs += struct.pack(">hHB", i - 1, 0xFFFF, 0) + pos.to_bytes(3, "big") + be32(0)
            pos += 4 + len(t)
        types = struct.pack(">H", 0) + b"blkx" + struct.pack(">HH", len(tables) - 1, 10)
        tl_off = 28
        mp = bytearray(28)
        mp[24:26] = struct.pack(">H", tl_off)
        mp[26:28] = struct.pack(">H", tl_off + len(types) + len(refs))
        mp += types + refs
        header = be32(256) + be32(256 + len(data)) + be32(len(data)) + be32(len(mp))
        mp[0:16] = header
        rsrc = header + b"\0" * (256 - 16) + data + bytes(mp)
        k[40:48] = be64(len(body))
        k[48:56] = be64(len(rsrc))
        body += rsrc
    return bytes(body) + bytes(k)


def gpt_disk(vol, first=64):
    """A GPT disk with the volume at sector `first`: protective MBR, header,
    entries, the volume, backup entries and header."""
    vs = len(vol) // SECTOR
    total = first + vs + 33
    d = bytearray(total * SECTOR)
    d[first * SECTOR:(first + vs) * SECTOR] = vol
    mbr = bytearray(512)
    mbr[446 + 4] = 0xEE
    mbr[446 + 8:446 + 12] = struct.pack("<I", 1)
    mbr[446 + 12:446 + 16] = struct.pack("<I", min(total - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xAA"
    d[:512] = mbr
    # Apple HFS+ partition type GUID
    hfs = bytes.fromhex("48465300-0000-11AA-AA11-00306543ECAC".replace("-", ""))
    guid = lambda a, b, c, dd: struct.pack("<IHH", a, b, c) + dd
    ptype = guid(0x48465300, 0, 0x11AA, bytes.fromhex("AA1100306543ECAC"))
    ent = bytearray(128 * 128)
    ent[0:16] = ptype
    ent[16:32] = hashlib.md5(b"part").digest()
    ent[32:40] = struct.pack("<Q", first)
    ent[40:48] = struct.pack("<Q", first + vs - 1)
    ent[56:56 + 18] = "disk image".encode("utf-16-le")
    ecrc = zlib.crc32(bytes(ent)) & 0xFFFFFFFF

    def header(cur, other, entries_at, first_usable, last_usable):
        h = bytearray(92)
        h[0:8] = b"EFI PART"
        h[8:12] = struct.pack("<I", 0x10000)
        h[12:16] = struct.pack("<I", 92)
        h[24:32] = struct.pack("<Q", cur)
        h[32:40] = struct.pack("<Q", other)
        h[40:48] = struct.pack("<Q", first_usable)
        h[48:56] = struct.pack("<Q", last_usable)
        h[56:72] = hashlib.md5(b"disk").digest()
        h[72:80] = struct.pack("<Q", entries_at)
        h[80:84] = struct.pack("<I", 128)
        h[84:88] = struct.pack("<I", 128)
        h[88:92] = struct.pack("<I", ecrc)
        h[16:20] = struct.pack("<I", zlib.crc32(bytes(h)) & 0xFFFFFFFF)
        return bytes(h)

    d[512:512 + 92] = header(1, total - 1, 2, 34, total - 34)
    d[2 * 512:2 * 512 + len(ent)] = ent
    d[(total - 33) * 512:(total - 33) * 512 + len(ent)] = ent
    d[(total - 1) * 512:(total - 1) * 512 + 92] = header(total - 1, 1, total - 33, 34, total - 34)
    return bytes(d), first, vs


def gpt_parts(total, first, vs):
    return [
        ("Protective Master Boot Record", 0, 1),
        ("GPT Header", 1, 1),
        ("GPT Partition Data", 2, 32),
        ("Apple_Free", 34, first - 34),
        ("disk image (Apple_HFS : 3)", first, vs),
        ("Apple_Free", first + vs, 0),
        ("Backup GPT Data", total - 33, 32),
        ("Backup GPT Header", total - 1, 1),
    ]


def write_sparse(path, data):
    """Same bytes as a plain write; blocks of zeros become holes."""
    zero = bytes(65536)
    with open(path, "wb") as f:
        for i in range(0, len(data), len(zero)):
            piece = data[i:i + len(zero)]
            if piece != zero:
                f.seek(i)
                f.write(piece)
        f.truncate(len(data))


def out_dir(arg):
    root = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
    base = os.environ.get("RAWFS_FIXTURES_OUT") or os.path.join(root, "target", "images")
    out = arg or os.path.join(base, "container-dmg")
    if (os.path.realpath(out) + os.sep).startswith(os.path.join(root, "fixtures") + os.sep):
        sys.exit("refusing to write under fixtures/: " + out)
    os.makedirs(out, exist_ok=True)
    return out


def emit_dmg(path, disk, parts, kind, crc, layout="xml"):
    write_sparse(path, build_dmg(disk, parts, kind, crc, layout))


def sparse_bundle(disk, path, band, version):
    os.makedirs(os.path.join(path, "bands"), exist_ok=True)
    size = len(disk)
    open(os.path.join(path, "token"), "wb").close()
    info = ('<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
            '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0">\n<dict>\n'
            '\t<key>CFBundleInfoDictionaryVersion</key>\n\t<string>6.0</string>\n'
            '\t<key>band-size</key>\n\t<integer>%d</integer>\n'
            '\t<key>bundle-backing-version</key>\n\t<integer>%d</integer>\n'
            '\t<key>diskimage-bundle-type</key>\n\t<string>com.apple.diskimage.sparsebundle</string>\n'
            '\t<key>size</key>\n\t<integer>%d</integer>\n</dict>\n</plist>\n' % (band, version, size))
    open(os.path.join(path, "Info.plist"), "w").write(info)
    open(os.path.join(path, "Info.bckup"), "w").write(info)
    for i in range((size + band - 1) // band):
        piece = disk[i * band:(i + 1) * band]
        if any(piece):
            write_sparse(os.path.join(path, "bands", "%x" % i), piece)


def sparse_image(disk, path, per_band):
    band = per_band * SECTOR
    nb = (len(disk) // SECTOR + per_band - 1) // per_band
    used = [i for i in range(nb) if any(disk[i * band:(i + 1) * band])]
    used.reverse()  # slots out of disk order
    # The header is as long as the table of the bands in the file needs.
    header_size = max(4096, -(-(64 + 4 * len(used)) // 4096) * 4096)
    h = bytearray(header_size)
    h[0:4] = b"sprs"
    h[4:8] = be32(3)
    h[8:12] = be32(per_band)
    h[12:16] = be32(1)
    h[16:20] = be32(len(disk) // SECTOR)
    body = bytearray()
    for slot, i in enumerate(used):
        h[64 + slot * 4:68 + slot * 4] = be32(i + 1)
        piece = disk[i * band:(i + 1) * band]
        body += piece + b"\0" * (band - len(piece))
    write_sparse(path, bytes(h) + bytes(body))


def main():
    raw = open(sys.argv[1], "rb").read()
    out = out_dir(sys.argv[2] if len(sys.argv) > 2 else None)
    if len(raw) % SECTOR:
        raw += b"\0" * (SECTOR - len(raw) % SECTOR)
    sectors = len(raw) // SECTOR
    whole = [("disk image (Apple_HFS : 0)", 0, sectors)]
    gdisk, first, vs = gpt_disk(raw)
    gparts = gpt_parts(len(gdisk) // SECTOR, first, vs)
    gparts = [p for p in gparts if p[2] > 0]
    disks = {}
    jobs = []

    with ProcessPoolExecutor(os.cpu_count() or 1) as pool:
        def write(name, disk, make, *args):
            """make(path, disk, *args) writes the image that reads as `disk`."""
            jobs.append(pool.submit(make, os.path.join(out, name), disk, *args))
            disks[name] = hashlib.sha256(disk).hexdigest()

        write("udco.dmg", raw, emit_dmg, whole, "adc", True)  # the slowest first
        write("udbz.dmg", raw, emit_dmg, whole, "bzip2", True)
        write("ulfo.dmg", raw, emit_dmg, whole, "lzfse", True)
        write("udrw.dmg", raw, emit_dmg, whole, "raw", False)
        write("udrw-crc.dmg", raw, emit_dmg, whole, "raw", True)
        write("udrw-gpt.dmg", gdisk, emit_dmg, gparts, "raw", False)
        write("udzo.dmg", raw, emit_dmg, whole, "zlib", True)
        write("udzo-gpt.dmg", gdisk, emit_dmg, gparts, "zlib", True)
        write("udzo-rsrc.dmg", raw, emit_dmg, whole, "zlib", False, "rsrc")
        # (sparse_bundle and sparse_image take the disk first)
        for name, disk, make, args in (
                ("gpt.sparsebundle", gdisk, sparse_bundle, (1 << 20, 2)),
                ("small.sparsebundle", raw, sparse_bundle, (1 << 18, 1)),
                ("plain.sparseimage", raw, sparse_image, (2048,)),
                ("gpt.sparseimage", gdisk, sparse_image, (512,))):
            jobs.append(pool.submit(make, disk, os.path.join(out, name), *args))
            disks[name] = hashlib.sha256(disk).hexdigest()
        if len(sys.argv) > 3:
            # More than 1008 bands in the file: the header is longer than 4096 bytes.
            many = open(sys.argv[3], "rb").read()
            jobs.append(pool.submit(sparse_image, many, os.path.join(out, "many.sparseimage"), 64))
            disks["many.sparseimage"] = hashlib.sha256(many).hexdigest()
        for j in jobs:
            j.result()
    with open(os.path.join(out, "DISKS.sha256"), "w") as f:
        for k in sorted(disks):
            f.write("%s  %s\n" % (disks[k], k))


if __name__ == "__main__":
    main()
