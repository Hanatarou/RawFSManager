#!/usr/bin/env python3
"""Hand-built AFF4 volumes for the container-forensic tests (a test helper only).

No stock tool writes every variant the reader supports (lz4 and deflate
image streams, a ZIP64 directory, a stream with no map), so this writes them
from the AFF4 standard: a stored-only ZIP volume with `container.description`,
`version.txt`, an `information.turtle`, bevies `<stream>/NNNNNNNN` with their
`.index` (12 byte entries: u64 offset, u32 length), and a map
(`<map>/map`: 28 byte entries, `<map>/idx`: the target URNs).

    make_aff4_fixtures.py RAW [OUTDIR]

OUTDIR defaults to $RAWFS_FIXTURES_OUT/container-forensic (target/images when
unset) and may not be under fixtures/. The variants are built side by side.

The disk SHA-256 is printed as `name sha256`; tools/aff4_judge.py reads the
files back with pyaff4 (which cannot read the lz4 ones: it writes and expects
a size header python-lz4 does not store, so python-lz4 is their judge).
"""
import hashlib
import os
import struct
import sys
import uuid
import zlib
from concurrent.futures import ProcessPoolExecutor

SCHEMA = "http://aff4.org/Schema#"
CHUNK = 32768
PER_BEVY = 64

METHODS = {
    "zlib": "https://www.ietf.org/rfc/rfc1950.txt",
    "deflate": "https://tools.ietf.org/html/rfc1951",
    "snappy": "http://code.google.com/p/snappy/",
    "lz4": "https://code.google.com/p/lz4/",
    "stored": SCHEMA + "NullCompressor",
}


def compress(method, chunk):
    if method == "zlib":
        return zlib.compress(chunk)
    if method == "deflate":
        c = zlib.compressobj(9, zlib.DEFLATED, -15)
        return c.compress(chunk) + c.flush()
    if method == "snappy":
        import snappy
        return snappy.compress(chunk)
    if method == "lz4":
        import lz4.block
        return lz4.block.compress(chunk, store_size=False)
    return chunk


def decompress(method, data):
    if len(data) == CHUNK or method == "stored":
        return data
    if method == "zlib":
        return zlib.decompress(data)
    if method == "deflate":
        return zlib.decompress(data, -15)
    if method == "snappy":
        import snappy
        return snappy.decompress(data)
    import lz4.block
    return lz4.block.decompress(data, uncompressed_size=CHUNK)


class Zip:
    """A stored-only ZIP writer; `zip64` puts every size and offset of the
    central directory in ZIP64 extra fields."""

    def __init__(self, zip64):
        self.zip64 = zip64
        self.out = bytearray()
        self.entries = []

    def add(self, name, data):
        n = name.encode()
        crc = zlib.crc32(data)
        self.entries.append((n, crc, len(data), len(self.out)))
        self.out += struct.pack("<IHHHHHIIIHH", 0x04034B50, 45, 0, 0, 0, 0x21, crc, len(data), len(data), len(n), 0)
        self.out += n + data

    def finish(self):
        cd_at = len(self.out)
        cd = bytearray()
        for n, crc, size, off in self.entries:
            if self.zip64:
                extra = struct.pack("<HHQQQ", 1, 24, size, size, off)
                cd += struct.pack("<IHHHHHHIIIHHHHHII", 0x02014B50, 45, 45, 0, 0, 0, 0x21, crc,
                                  0xFFFFFFFF, 0xFFFFFFFF, len(n), len(extra), 0, 0, 0, 0, 0xFFFFFFFF)
                cd += n + extra
            else:
                cd += struct.pack("<IHHHHHHIIIHHHHHII", 0x02014B50, 45, 45, 0, 0, 0, 0x21, crc,
                                  size, size, len(n), 0, 0, 0, 0, 0, off)
                cd += n
        self.out += cd
        if self.zip64:
            at = len(self.out)
            self.out += struct.pack("<IQHHIIQQQQ", 0x06064B50, 44, 45, 45, 0, 0,
                                    len(self.entries), len(self.entries), len(cd), cd_at)
            self.out += struct.pack("<IIQI", 0x07064B50, 0, at, 1)
            self.out += struct.pack("<IHHHHIIH", 0x06054B50, 0, 0, 0xFFFF, 0xFFFF, 0xFFFFFFFF, 0xFFFFFFFF, 0)
        else:
            self.out += struct.pack("<IHHHHIIH", 0x06054B50, 0, 0, len(self.entries), len(self.entries),
                                    len(cd), cd_at, 0)
        return bytes(self.out)


def enc(urn):
    return urn.replace(":", "%3A").replace("/", "%2F")


def turtle(volume, items):
    lines = [f"@prefix :      <{volume}> .",
             "@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .",
             "@prefix aff4:  <http://aff4.org/Schema#> .", ""]
    for subject, props in items:
        lines.append(f"<{subject}>")
        body = []
        for key, val in props:
            body.append(f"        {key:<24} {val}")
        lines.append(" ;\n".join(body) + " .\n")
    return "\n".join(lines)


def stream_members(z, urn, method, data):
    """Writes `data` (a multiple of CHUNK) as an image stream; returns its turtle properties."""
    chunks = [data[i:i + CHUNK] for i in range(0, len(data), CHUNK)]
    for b in range(0, len(chunks), PER_BEVY):
        bevy, index = bytearray(), bytearray()
        for c in chunks[b:b + PER_BEVY]:
            packed = compress(method, c)
            if len(packed) >= CHUNK - 16:
                packed = c  # stored as it is: a chunk as long as a chunk is not compressed
            index += struct.pack("<QI", len(bevy), len(packed))
            bevy += packed
        name = f"{enc(urn)}/{b // PER_BEVY:08d}"
        z.add(name, bytes(bevy))
        z.add(name + ".index", bytes(index))
    return [("a", "aff4:ImageStream"),
            ("aff4:chunkSize", f'"{CHUNK}"^^xsd:int'),
            ("aff4:chunksInSegment", f'"{PER_BEVY}"^^xsd:int'),
            ("aff4:compressionMethod", f"<{METHODS[method]}>"),
            ("aff4:size", f'"{len(data)}"^^xsd:long')]


def build(raw, method, zip64=False, layout="map"):
    """layout: "map" (a map that covers the whole disk), "gaps" (only the non-zero
    blocks are mapped, the gap stream says the rest is zeros) or "direct" (no map)."""
    vol = "aff4://" + str(uuid.uuid4())
    z = Zip(zip64)
    z.add("container.description", vol.encode())
    z.add("version.txt", b"major=1\nminor=0\ntool=rawfs-fixture-generator\n")
    items = []
    image, mapu, stream = ("aff4://" + str(uuid.uuid4()) for _ in range(3))
    if layout == "direct":
        # A single image stream holding the whole disk, no image object and no map.
        items.append((stream, stream_members(z, stream, method, raw)))
    else:
        # Only the non-zero blocks are stored; the map leaves the rest to the gap stream.
        blocks = [i for i in range(0, len(raw), CHUNK) if any(raw[i:i + CHUNK])]
        packed = b"".join(raw[i:i + CHUNK] for i in blocks)
        ranges, pos = [], 0
        for i in blocks:
            if ranges and ranges[-1][0] + ranges[-1][1] == i:
                ranges[-1][1] += CHUNK
            else:
                ranges.append([i, CHUNK, pos])
            pos += CHUNK
        if layout == "map":
            # Cover the zero blocks with explicit ranges of the Zero stream (target 1).
            covered, at = [], 0
            for s_, n_, t_ in ranges:
                if s_ > at:
                    covered.append((at, s_ - at, 0, 1))
                covered.append((s_, n_, t_, 0))
                at = s_ + n_
            if at < len(raw):
                covered.append((at, len(raw) - at, 0, 1))
        else:
            covered = [(s_, n_, t_, 0) for s_, n_, t_ in ranges]
        targets = [stream, SCHEMA + "Zero"]
        if method == "stored":
            # An uncompressed disk is a plain zip member, not a bevy stream.
            z.add(enc(stream), packed)
            stream_props = [("a", "aff4:ZipSegment"), ("aff4:size", f'"{len(packed)}"^^xsd:long')]
        else:
            stream_props = stream_members(z, stream, method, packed)
        z.add(f"{enc(mapu)}/map", b"".join(struct.pack("<QQQI", *c) for c in covered))
        z.add(f"{enc(mapu)}/idx", "\n".join(targets).encode())
        items.append((stream, stream_props))
        items.append((mapu, [("a", "aff4:Map"), ("aff4:size", f'"{len(raw)}"^^xsd:long'),
                             ("aff4:dependentStream", f"<{stream}>"),
                             ("aff4:mapGapDefaultStream", "aff4:Zero")]))
        items.append((image, [("a", "aff4:Image , aff4:DiskImage , aff4:ContiguousImage"),
                              ("aff4:dataStream", f"<{mapu}>"),
                              ("aff4:size", f'"{len(raw)}"^^xsd:long'),
                              ("aff4:blockSize", '"512"^^xsd:int')]))
    z.add("information.turtle", turtle(vol, items).encode())
    return z.finish()


# The symbolic disk: 40 MiB of stored data and symbolic ranges, cut at odd offsets.
MIB = 1 << 20
SYMBOLIC = "aff4-symbolic-zlib"


def tile(text):
    return (text * (MIB // len(text) + 1))[:MIB]


def stored_bytes(n):
    """Deterministic, compressible, different at every position."""
    out, i = bytearray(), 0
    while len(out) < n:
        out += hashlib.sha256(b"aff4-symbolic-%d" % i).hexdigest().encode() * 32
        i += 1
    return bytes(out[:n])


def build_symbolic():
    """A map over stored data and every kind of symbolic stream; returns
    (volume bytes, the disk it must read back as). A symbolic range is read at
    its target offset, inside a text tile of 1 MiB."""
    kinds = [("Zero", b"\x00"), ("SymbolicStreamFF", b"\xff"), ("SymbolicStream61", b"a"),
             ("UnknownData", b"UNKNOWN"), ("UnreadableData", b"UNREADABLEDATA")]
    tiles = [tile(t) for _, t in kinds]
    size = 40 * MIB
    data = stored_bytes(12 * MIB)  # six bevies of 2 MiB
    disk, entries, at, used, turn = bytearray(), [], 0, 0, 0
    while at < size:
        if turn % 2 == 0 and used < len(data):
            n = min(1234567, len(data) - used, size - at)
            entries.append((at, n, used, 0))
            disk += data[used:used + n]
            used += n
        else:
            k = (turn // 2) % len(kinds)
            # longer than a tile on every third range; the offset in the target
            # is the disk offset, or just short of a tile boundary
            n = min(1500001 if turn % 3 == 0 else 700003, size - at)
            off = at if turn % 4 == 1 else 3 * MIB - 5
            entries.append((at, n, off, 1 + k))
            t, o = tiles[k], off % MIB
            disk += (t[o:] + t * (n // MIB + 1))[:n]
        at += n
        turn += 1
    vol = "aff4://" + "5b0c0000-0000-4000-8000-000000000001"
    image, mapu, stream = ("aff4://5b0c0000-0000-4000-8000-00000000000%d" % i for i in (2, 3, 4))
    z = Zip(False)
    z.add("container.description", vol.encode())
    z.add("version.txt", b"major=1\nminor=0\ntool=rawfs-fixture-generator\n")
    props = stream_members(z, stream, "zlib", data)
    z.add(f"{enc(mapu)}/map", b"".join(struct.pack("<QQQI", *e) for e in entries))
    z.add(f"{enc(mapu)}/idx", "\n".join([stream] + [SCHEMA + k for k, _ in kinds]).encode())
    items = [(stream, props),
             (mapu, [("a", "aff4:Map"), ("aff4:size", f'"{size}"^^xsd:long'),
                     ("aff4:dependentStream", f"<{stream}>")]),
             (image, [("a", "aff4:Image , aff4:DiskImage , aff4:ContiguousImage"),
                      ("aff4:dataStream", f"<{mapu}>"), ("aff4:size", f'"{size}"^^xsd:long'),
                      ("aff4:blockSize", '"512"^^xsd:int')])]
    z.add("information.turtle", turtle(vol, items).encode())
    return z.finish(), bytes(disk)


def emit_symbolic(out):
    volume, disk = build_symbolic()
    with open(f"{out}/{SYMBOLIC}.aff4", "wb") as f:
        f.write(volume)
    print(SYMBOLIC, hashlib.sha256(disk).hexdigest())


def out_dir(arg):
    root = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
    base = os.environ.get("RAWFS_FIXTURES_OUT") or os.path.join(root, "target", "images")
    out = arg or os.path.join(base, "container-forensic")
    if (os.path.realpath(out) + os.sep).startswith(os.path.join(root, "fixtures") + os.sep):
        sys.exit("refusing to write under fixtures/: " + out)
    os.makedirs(out, exist_ok=True)
    return out


def emit(job):
    path, raw, method, zip64, layout = job
    with open(path, "wb") as f:
        f.write(build(raw, method, zip64, layout))


if __name__ == "__main__":
    raw = open(sys.argv[1], "rb").read()
    out = out_dir(sys.argv[2] if len(sys.argv) > 2 else None)
    assert len(raw) % CHUNK == 0
    digest = hashlib.sha256(raw).hexdigest()
    variants = [
        ("aff4-map-zlib", "zlib", False, "map"),
        ("aff4-map-snappy", "snappy", False, "map"),
        ("aff4-map-lz4", "lz4", False, "map"),
        ("aff4-map-deflate", "deflate", False, "map"),
        ("aff4-map-stored", "stored", False, "map"),
        ("aff4-gaps-zlib", "zlib", False, "gaps"),
        ("aff4-map-snappy-zip64", "snappy", True, "map"),
        ("aff4-direct-zlib", "zlib", False, "direct"),
        ("aff4-direct-lz4", "lz4", False, "direct"),
    ]
    jobs = [(f"{out}/{name}.aff4", raw, method, zip64, layout) for name, method, zip64, layout in variants]
    with ProcessPoolExecutor(min(len(jobs), os.cpu_count() or 1)) as pool:
        # in the listed order: the caller reads these lines
        for (name, *_), _ in zip(variants, pool.map(emit, jobs)):
            print(name, digest)
    emit_symbolic(out)  # its own disk, so its own hash
