"""Test helper: a tiny bzip2 encoder that can make a randomised block, which
modern bzip2 never writes, so the decoder of the program has a vector for it.
`bzip2 -dc` is the judge (the script checks the stream with it). The table of
random numbers is read from libbz2: make_bzip2_randomised.py [libbz2.so].
"""
import struct, sys, zlib, subprocess
lib = sys.argv[1] if len(sys.argv) > 1 else '/usr/lib/x86_64-linux-gnu/libbz2.so.1.0.4'
blob = open(lib, 'rb').read()
at = blob.find(struct.pack('<4i', 619, 720, 127, 481))
rn = list(struct.unpack('<512i', blob[at:at + 2048]))
def crc(d):
    c = 0xFFFFFFFF
    for b in d:
        c ^= b << 24
        for _ in range(8):
            c = ((c << 1) ^ 0x04C11DB7) & 0xFFFFFFFF if c & 0x80000000 else (c << 1) & 0xFFFFFFFF
    return c ^ 0xFFFFFFFF
class W:
    def __init__(s): s.bits = []
    def put(s, v, n):
        for i in range(n - 1, -1, -1): s.bits.append((v >> i) & 1)
    def bytes(s):
        b = s.bits + [0] * (-len(s.bits) % 8)
        return bytes(int(''.join(map(str, b[i:i + 8])), 2) for i in range(0, len(b), 8))
def encode(data, randomise):
    n = len(data)
    mask = []
    tog = 0; pos = 0
    for i in range(n):
        if tog == 0:
            tog = rn[pos]; pos = (pos + 1) % 512
        tog -= 1
        mask.append(1 if tog == 1 else 0)
    blk = bytes(b ^ (m if randomise else 0) for b, m in zip(data, mask))
    rots = sorted(range(n), key=lambda i: blk[i:] + blk[:i])
    orig = rots.index(0)
    last = bytes(blk[(r - 1) % n] for r in rots)
    used = sorted(set(blk))
    idx = {b: i for i, b in enumerate(used)}
    mtf = list(range(len(used)))
    syms = []; zrun = 0
    def flush():
        nonlocal zrun
        while zrun > 0:
            if zrun & 1: syms.append(0); zrun -= 1
            else: syms.append(1); zrun -= 2
            zrun >>= 1
    for b in last:
        p = mtf.index(idx[b])
        if p == 0: zrun += 1
        else:
            flush(); mtf.pop(p); mtf.insert(0, idx[b]); syms.append(p + 1)
    flush()
    eob = len(used) + 1
    syms.append(eob)
    alpha = len(used) + 2
    L = max(1, (alpha - 1).bit_length())
    w = W()
    for ch in b'BZh9': w.put(ch, 8)
    w.put(0x314159265359, 48); w.put(crc(data), 32)
    w.put(1 if randomise else 0, 1); w.put(orig, 24)
    ranges = 0
    for b in used: ranges |= 0x8000 >> (b >> 4)
    w.put(ranges, 16)
    for hi in range(16):
        if ranges & (0x8000 >> hi):
            m = 0
            for b in used:
                if b >> 4 == hi: m |= 0x8000 >> (b & 15)
            w.put(m, 16)
    w.put(2, 3)
    nsel = -(-len(syms) // 50)
    w.put(nsel, 15)
    for _ in range(nsel): w.put(0, 1)
    for _ in range(2):
        w.put(L, 5)
        for _ in range(alpha): w.put(0, 1)
    for s in syms: w.put(s, L)
    w.put(0x177245385090, 48); w.put(crc(data), 32)  # one block: combined == block crc
    return w.bytes()
data = (b"randomised block, the obsolete bzip2 feature. " * 7 + bytes(range(30, 90)))[:400]
z = encode(data, True)
z0 = encode(data, False)
for name, zz in (("rand", z), ("plain", z0)):
    r = subprocess.run(['bzip2', '-dc'], input=zz, capture_output=True)
    print(name, r.returncode, r.stdout == data, r.stderr[:80])
print(len(z)); print(', '.join('0x%02x' % b for b in z))
