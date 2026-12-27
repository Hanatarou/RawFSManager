#!/usr/bin/env python3
"""Rewrites the pattern-fill chunks of a single segment Ex01 file the way the
EWF2 specification (and the libewf reader) has them.

libewf 20240506 writes a pattern-fill chunk as flags COMPRESSED|PATTERN_FILL,
size 8 and an offset that points at 8 pattern bytes in the sector data, but
its reader (and the specification) keep the 8 pattern bytes in the offset field
of the table entry and a size of 0. Both layouts are kept as fixtures: the file
as libewf wrote it, and this one, which libewf itself reads (ewfverify agrees).

    ewf2_pattern_spec.py IN.Ex01 OUT.Ex01
"""
import struct
import sys
import zlib


def sections(d):
    pos = len(d) - 64
    out = []
    while True:
        t, fl, prev, size = struct.unpack_from("<IIQQ", d, pos)
        out.append((t, pos - size, size, pos))
        if prev == 0:
            return out
        pos = prev


def main(src, dst):
    d = bytearray(open(src, "rb").read())
    for t, start, size, desc in sections(d):
        if t == 0x04:
            n = struct.unpack_from("<I", d, start + 8)[0]
            for i in range(n):
                at = start + 32 + 16 * i
                off, sz, fl = struct.unpack_from("<QII", d, at)
                if fl == 5 and sz == 8:
                    struct.pack_into("<QII", d, at, struct.unpack_from("<Q", d, off)[0], 0, fl)
            end = start + 32 + 16 * n
            struct.pack_into("<I", d, end, zlib.adler32(bytes(d[start + 32:end])))
    open(dst, "wb").write(bytes(d))


if __name__ == "__main__":
    main(*sys.argv[1:3])
