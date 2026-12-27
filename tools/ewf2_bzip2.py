#!/usr/bin/env python3
"""Rewrites a single segment Ex01 file in the zlib method whose chunks are not
compressed (`ewfacquire -c none`) with bzip2 (EWF2 compression method 2): every
chunk and the device information and case data text become bzip2 streams.
libewf 20240506 writes zlib only, so this is how the bzip2 fixture is made;
it prints the SHA-256 of the chunks it packed (every one is decoded back
with Python's bz2 before it is written)."""
import bz2
import hashlib
import struct
import sys
import zlib

HEADER, DESC = 32, 64


def sections(d):
    pos = len(d) - DESC
    out = []
    while True:
        t, fl, prev, size = struct.unpack_from("<IIQQ", d, pos)
        out.append((t, fl, pos - size, size))
        if prev == 0:
            return out[::-1]
        pos = prev


def descriptor(kind, flags, previous, size, payload):
    d = bytearray(DESC)
    struct.pack_into("<IIQQII", d, 0, kind, flags, previous, size, DESC, 0)
    d[32:48] = hashlib.md5(payload).digest()
    struct.pack_into("<I", d, 60, zlib.adler32(bytes(d[:60])))
    return bytes(d)


def main(src, dst):
    d = open(src, "rb").read()
    assert struct.unpack_from("<H", d, 10)[0] == 1, "the input must be a zlib method file"
    secs = sections(d)
    table = next(d[st:st + sz] for k, _, st, sz in secs if k == 0x04)
    out = bytearray(d[:HEADER])
    struct.pack_into("<H", out, 10, 2)
    entries = bytearray()
    disk = hashlib.sha256()
    previous = 0
    for kind, flags, start, size in secs:
        payload = d[start:start + size]
        if kind in (1, 2):
            payload = bz2.compress(zlib.decompress(payload))
        elif kind == 3:
            # the chunks, packed one after the other
            payload = bytearray()
            n = struct.unpack_from("<I", table, 8)[0]
            for i in range(n):
                off, ln, fl = struct.unpack_from("<QII", table, 32 + 16 * i)
                if fl & 4:
                    entries += struct.pack("<QII", off, ln, fl)
                    continue
                data = d[off:off + ln - 4] if fl & 2 else d[off:off + ln]
                packed = bz2.compress(data)
                assert bz2.decompress(packed) == data
                disk.update(data)
                entries += struct.pack("<QII", len(out) + len(payload), len(packed), 1)
                payload += packed
            payload = bytes(payload)
        elif kind == 4:
            head = table[:16]
            payload = head + struct.pack("<I", zlib.adler32(head)) + table[20:32]
            payload += bytes(entries) + struct.pack("<I", zlib.adler32(bytes(entries))) + bytes(12)
        out += payload
        at = len(out)
        out += descriptor(kind, flags, previous, len(payload), payload)
        previous = at
    open(dst, "wb").write(bytes(out))
    print(disk.hexdigest())


if __name__ == "__main__":
    main(*sys.argv[1:3])
