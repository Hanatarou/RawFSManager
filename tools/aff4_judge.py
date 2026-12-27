#!/usr/bin/env python3
"""Reads an AFF4 volume with pyaff4 (the reference implementation) and prints
`size sha256` of its disk, or with `--lz4` decodes the lz4 bevies of a volume
made by make_aff4_fixtures.py with python-lz4 and prints the same.

    aff4_judge.py FILE
"""
import hashlib
import os
import sys


ANSWERED = []


def pyaff4_disk(path):
    from pyaff4 import container, rdfvalue
    with container.Container.openURNtoContainer(rdfvalue.URN.FromFileName(path)) as c:
        s = c.dataStream
        s.SeekRead(0)
        h, n = hashlib.sha256(), 0
        while n < s.Size():
            d = s.Read(min(1 << 20, s.Size() - n))
            if not d:
                break
            h.update(d)
            n += len(d)
        print(n, h.hexdigest())
        sys.stdout.flush()
        ANSWERED.append(True)
    # pyaff4 trips over its own object cache while closing; the answer is out.


if __name__ == "__main__":
    try:
        pyaff4_disk(sys.argv[1])
    except RuntimeError:
        # Only the close after the answer may fail; before it, this is an error.
        if not ANSWERED:
            raise
    os._exit(0)
