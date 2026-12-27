"""Helpers of fixtures/container-vhd/gen.sh: test trees, raw disks and the
differencing images (VHD, VHDX, VDI) that qemu-img cannot make, written from
the format specifications (an independent writer of the formats the Rust
reader and writer handle).

  container_vhd_gen.py tree DIR TAG            files of one test tree (+ DIR.manifest)
  container_vhd_gen.py disk EXT4 OUT TAG       ext4 image padded to the disk size
  container_vhd_gen.py vhd-diff ...            differencing VHD
  container_vhd_gen.py vhdx-diff ...           differencing VHDX
  container_vhd_gen.py vdi-diff ...            differencing VDI
  container_vhd_gen.py vhdx-log ...            VHDX with a log to replay
  container_vhd_gen.py vhd-nofooter ...        dynamic VHD whose footer at the end is gone
"""
import hashlib
import os
import struct
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from data import blob  # noqa: E402

DISK = 25171968  # 24 MiB + 6 KiB: what Virtual PC geometry gives for "24M"
FS_SIZE = 12 << 20
JUNK_AT = 20 << 20
MIB = 1 << 20
EPOCH_2000 = 946684800


def up(v, to):
    return -(-v // to) * to


def crc32c(data):
    t = crc32c.table
    c = 0xFFFFFFFF
    for b in data:
        c = t[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


crc32c.table = []
for _i in range(256):
    _c = _i
    for _ in range(8):
        _c = (_c >> 1) ^ 0x82F63B78 if _c & 1 else _c >> 1
    crc32c.table.append(_c)


def guid(text):
    h = bytes.fromhex(text.replace("-", "").replace("{", "").replace("}", ""))
    return h[0:4][::-1] + h[4:6][::-1] + h[6:8][::-1] + h[8:]


def guid_text(b):
    return "%s-%s-%s-%s-%s" % (b[0:4][::-1].hex(), b[4:6][::-1].hex(), b[6:8][::-1].hex(), b[8:10].hex(), b[10:].hex())


def det_id(tag):
    """A fixed 16-byte identifier from a tag (deterministic images)."""
    return hashlib.sha256(tag.encode()).digest()[:16]


# ---- trees and disks -----------------------------------------------------------

def make_tree(root, tag):
    os.makedirs(root, exist_ok=True)
    spec = [("hello.txt", 14), ("empty", 0), ("one", 1), ("blk4095", 4095), ("blk4096", 4096),
            ("blk4097", 4097), ("mid.bin", 1 << 20), ("big.bin", 3_000_017)]
    for d in ("docs", "docs/deep/er", "media"):
        os.makedirs(os.path.join(root, d), exist_ok=True)
    spec += [("docs/readme.txt", 700), ("docs/deep/er/leaf", 123457), ("media/a.dat", 262144), ("media/b.dat", 524287)]
    lines = []
    for name, n in spec:
        data = b"hello, world!\n" if name == "hello.txt" else blob(f"{tag}:{name}", n)
        with open(os.path.join(root, name), "wb") as f:
            f.write(data)
        lines.append(f"{hashlib.sha256(data).hexdigest()}  /{name}")
    with open(root.rstrip("/") + ".manifest", "w") as f:
        f.write("\n".join(sorted(lines, key=lambda l: l.split("  ", 1)[1])) + "\n")


def make_disk(ext4, out, tag, tail):
    """The ext4 image, a hole of zeros up to 20 MiB, then the last 4 MiB of the
    disk: junk ("junk") or zeros ("zero")."""
    with open(ext4, "rb") as f:
        fs = f.read()
    fs = fs.ljust(JUNK_AT, b"\0")
    rest = DISK - JUNK_AT
    extra = blob(f"{tag}:tail", rest) if tail == "junk" else bytes(rest)
    with open(out, "wb") as f:
        f.write(fs + extra)
    print(hashlib.sha256(fs + extra).hexdigest())


def read_raw(path):
    with open(path, "rb") as f:
        return f.read().ljust(DISK, b"\0")[:DISK]


# ---- VHD ---------------------------------------------------------------------------

def vhd_geometry(size):
    total = min(size // 512, 65535 * 16 * 255)
    if total >= 65535 * 16 * 63:
        spt, heads = 255, 16
        cth = total // spt
    else:
        spt = 17
        cth = total // spt
        heads = max((cth + 1023) // 1024, 4)
        if cth >= heads * 1024 or heads > 16:
            spt, heads = 31, 16
            cth = total // spt
        if cth >= heads * 1024:
            spt, heads = 63, 16
            cth = total // spt
    return cth // heads, heads, spt


def vhd_sum(b, at):
    return (~(sum(b[:at]) + sum(b[at + 4:])) & 0xFFFFFFFF)


def vhd_footer(size, kind, data_offset, uid, ts):
    f = bytearray(512)
    f[0:8] = b"conectix"
    struct.pack_into(">II", f, 8, 2, 0x00010000)
    struct.pack_into(">QI", f, 16, data_offset, ts)
    f[28:32] = b"rfmg"
    struct.pack_into(">I", f, 32, 0x00010000)
    f[36:40] = b"Wi2k"
    struct.pack_into(">QQ", f, 40, size, size)
    cyl, heads, spt = vhd_geometry(size)
    struct.pack_into(">HBB", f, 56, cyl, heads, spt)
    struct.pack_into(">I", f, 60, kind)
    f[68:84] = uid
    struct.pack_into(">I", f, 64, vhd_sum(f, 64))
    return bytes(f)


def vhd_parent_info(path):
    with open(path, "rb") as f:
        f.seek(-512, 2)
        foot = f.read(512)
    return foot[68:84], struct.unpack(">I", foot[24:28])[0]


def vhd_diff(out, parent_vhd, parent_raw, child_raw, locators, tag):
    """locators: list of (code, text) with code in W2ru, W2ku, MacX."""
    size, bs = DISK, 2 * MIB
    puid, pts = vhd_parent_info(parent_vhd)
    parent, child = read_raw(parent_raw), read_raw(child_raw)
    nblocks = up(size, bs) // bs
    bitmap_bytes = up(bs // 512 // 8, 512)
    bat_off = 1536
    bat_bytes = up(nblocks * 4, 512)
    blobs = []
    for code, text in locators:
        data = text.encode("utf-16-le") if code.startswith("W2") else text.encode()
        blobs.append((code.encode(), data))
    loc_off = bat_off + bat_bytes
    entries = bytearray(8 * 24)
    cur = loc_off
    placed = []
    for i, (code, data) in enumerate(blobs):
        space = up(len(data), 512)
        struct.pack_into(">4sIIIQ", entries, i * 24, code, space // 512, len(data), 0, cur)
        placed.append((cur, data))
        cur += space
    first_block = up(cur, 512)
    bat = [0xFFFFFFFF] * nblocks
    body = bytearray()
    for b in range(nblocks):
        p, c = parent[b * bs:(b + 1) * bs].ljust(bs, b"\0"), child[b * bs:(b + 1) * bs].ljust(bs, b"\0")
        bits = bytearray(bitmap_bytes)
        data = bytearray(bs)
        any_diff = False
        for s in range(bs // 512):
            if p[s * 512:(s + 1) * 512] != c[s * 512:(s + 1) * 512]:
                any_diff = True
                bits[s // 8] |= 0x80 >> (s % 8)
                data[s * 512:(s + 1) * 512] = c[s * 512:(s + 1) * 512]
        if any_diff:
            bat[b] = (first_block + len(body)) // 512
            body += bits + data
    ts = int(os.environ.get("VHD_TS", "0")) or (int(time.time()) - EPOCH_2000)
    uid = det_id("vhd-diff:" + tag)
    foot = vhd_footer(size, 4, 512, uid, ts)
    h = bytearray(1024)
    h[0:8] = b"cxsparse"
    struct.pack_into(">QQIII", h, 8, 0xFFFFFFFFFFFFFFFF, bat_off, 0x00010000, nblocks, bs)
    h[40:56] = puid
    struct.pack_into(">I", h, 56, pts)
    h[64:64 + 512] = os.path.basename(parent_vhd).encode("utf-16-be").ljust(512, b"\0")[:512]
    h[576:576 + 192] = entries
    struct.pack_into(">I", h, 36, vhd_sum(h, 36))
    assert len(h) == 1024
    with open(out, "wb") as f:
        f.write(foot)
        f.write(h)
        f.write(b"".join(struct.pack(">I", e) for e in bat).ljust(bat_bytes, b"\xff"))
        f.seek(loc_off)
        for at, data in placed:
            f.seek(at)
            f.write(data.ljust(up(len(data), 512), b"\0"))
        f.seek(first_block)
        f.write(body)
        f.write(foot)


def vhd_nofooter(src, out):
    d = bytearray(open(src, "rb").read())
    d[-512:] = bytes(512)
    open(out, "wb").write(d)


# ---- VHDX --------------------------------------------------------------------------

def vhdx_crc_put(buf, at):
    buf[at:at + 4] = bytes(4)
    struct.pack_into("<I", buf, at, crc32c(bytes(buf)))


def vhdx_header(seq, file_guid, data_guid, log_guid, log_len, log_off):
    h = bytearray(4096)
    h[0:4] = b"head"
    struct.pack_into("<Q", h, 8, seq)
    h[16:32], h[32:48], h[48:64] = file_guid, data_guid, log_guid
    struct.pack_into("<HHIQ", h, 64, 0, 1, log_len, log_off)
    vhdx_crc_put(h, 4)
    return bytes(h)


def vhdx_read_headers(path):
    with open(path, "rb") as f:
        best = None
        for at in (64 << 10, 128 << 10):
            f.seek(at)
            h = f.read(4096)
            seq = struct.unpack("<Q", h[8:16])[0]
            if h[:4] == b"head" and (best is None or seq > best[0]):
                best = (seq, h, at)
    return best


def vhdx_regions(buf):
    count = struct.unpack("<I", buf[8:12])[0]
    out = {}
    for i in range(count):
        e = buf[16 + i * 32:48 + i * 32]
        off, ln, _req = struct.unpack("<QII", e[16:32])
        out[guid_text(e[:16])] = (off, ln)
    return out


R_BAT = "2dc27766-f623-4200-9d64-115e9bfd4a08"
R_META = "8b7ca206-4790-4b9a-b8fe-575f050f886e"


def vhdx_build(out, child_raw, tag, parent_vhdx=None, parent_raw=None, lsec=512, size=DISK):
    """A VHDX holding `child_raw`: differencing over `parent_vhdx` (holding
    `parent_raw`) or dynamic. The logical sector size is `lsec`."""
    bs = 2 * MIB
    ratio = (1 << 23) * lsec // bs
    payload = -(-size // bs)
    diff = parent_vhdx is not None
    entries = -(-payload // ratio) * (ratio + 1) if diff else payload + (payload - 1) // ratio
    bat_len = up(entries * 8, MIB)
    child = read_raw(child_raw)[:size].ljust(payload * bs, b"\0")
    parent = read_raw(parent_raw)[:size].ljust(payload * bs, b"\0") if diff else bytes(payload * bs)
    log_off, log_len, meta_off, bat_off = MIB, MIB, 2 * MIB, 3 * MIB
    bitmap_off = bat_off + bat_len
    first_block = bitmap_off + (MIB if diff else 0)
    bat = [0] * entries
    bitmap = bytearray(MIB)
    body = bytearray()
    spb = bs // lsec
    for b in range(payload):
        p, c = parent[b * bs:(b + 1) * bs], child[b * bs:(b + 1) * bs]
        valid = min(bs, size - b * bs)
        idx = b // ratio * (ratio + 1) + b % ratio
        differing = [s for s in range(spb) if p[s * lsec:(s + 1) * lsec] != c[s * lsec:(s + 1) * lsec]]
        if not differing:
            continue
        if not any(c[:valid]):
            bat[idx] = 2  # ZERO
            continue
        at = first_block + len(body)
        if not diff or len(differing) == spb:
            bat[idx] = at | 6
            body += c
            continue
        bat[idx] = at | 7
        data = bytearray(bs)
        for s in differing:
            bit = b % ratio * spb + s
            bitmap[bit // 8] |= 1 << (bit % 8)
            data[s * lsec:(s + 1) * lsec] = c[s * lsec:(s + 1) * lsec]
        body += data
    if diff:
        bat[ratio] = bitmap_off | 6
    items = []

    def item(g, data, flags):
        items.append((guid(g), data, flags))

    item("caa16737-fa36-4d43-b3b6-33f0aa44e76b", struct.pack("<II", bs, 2 if diff else 0), 4)
    item("2fa54224-cd1b-4876-b211-5dbed83bf4b8", struct.pack("<Q", size), 6)
    item("beca12ab-b2e6-4523-93ef-c309e000c746", det_id("vhdx-disk:" + tag), 6)
    item("8141bf1d-a96f-4709-ba47-f233a8faab5f", struct.pack("<I", lsec), 6)
    item("cda348c7-445d-4471-9cc9-e9885251c556", struct.pack("<I", 4096), 6)
    if diff:
        _seq, ph, _ = vhdx_read_headers(parent_vhdx)
        kv = [("parent_linkage", "{" + guid_text(ph[32:48]) + "}"),
              ("relative_path", ".\\" + os.path.basename(parent_vhdx)),
              ("absolute_win32_path", "C:\\vm\\" + os.path.basename(parent_vhdx))]
        loc = bytearray(guid("b04aefb7-d19e-4a81-b789-25b8e9445913") + struct.pack("<HH", 0, len(kv)))
        strs = bytearray()
        base = 20 + 12 * len(kv)
        ents = bytearray()
        for k, v in kv:
            kb, vb = k.encode("utf-16-le"), v.encode("utf-16-le")
            ents += struct.pack("<IIHH", base + len(strs), base + len(strs) + len(kb), len(kb), len(vb))
            strs += kb + vb
        item("a8d35f2d-b30b-454d-abf7-d3d84834ab0c", bytes(loc + ents + strs), 4)
    meta = bytearray(MIB)
    meta[0:8] = b"metadata"
    struct.pack_into("<H", meta, 10, len(items))
    off = 64 << 10
    for i, (g, data, flags) in enumerate(items):
        struct.pack_into("<16sIII", meta, 32 + i * 32, g, off, len(data), flags)
        meta[off:off + len(data)] = data
        off += 4096
    rt = bytearray(64 << 10)
    rt[0:4] = b"regi"
    struct.pack_into("<II", rt, 8, 2, 0)
    struct.pack_into("<16sQII", rt, 16, guid(R_BAT), bat_off, bat_len, 1)
    struct.pack_into("<16sQII", rt, 48, guid(R_META), meta_off, MIB, 1)
    vhdx_crc_put(rt, 4)
    fg, dg = det_id("vhdx-file:" + tag), det_id("vhdx-data:" + tag)
    with open(out, "wb") as f:
        head = bytearray(64 << 10)
        head[0:8] = b"vhdxfile"
        name = "rawfs-fixture".encode("utf-16-le")
        head[8:8 + len(name)] = name
        f.write(head)
        f.write(vhdx_header(2, fg, dg, bytes(16), log_len, log_off))
        f.seek(128 << 10)
        f.write(vhdx_header(1, fg, dg, bytes(16), log_len, log_off))
        f.seek(192 << 10)
        f.write(rt)
        f.write(rt)
        f.seek(log_off + log_len)
        f.write(meta)
        f.seek(bat_off)
        f.write(b"".join(struct.pack("<Q", e) for e in bat))
        if diff:
            f.seek(bitmap_off)
            f.write(bitmap)
        f.seek(first_block)
        f.write(body)
        f.truncate(first_block + len(body) + (MIB - len(body) % MIB) % MIB)


def vhdx_meta_item(d, meta_off, wanted):
    count = struct.unpack("<H", d[meta_off + 10:meta_off + 12])[0]
    for i in range(count):
        e = d[meta_off + 32 + i * 32:meta_off + 64 + i * 32]
        if guid_text(e[:16]) == wanted:
            off, ln = struct.unpack("<II", e[16:24])
            return d[meta_off + off:meta_off + off + ln]
    raise SystemExit("metadata item not found")


def vhdx_log(src, out, tag):
    """src: a dynamic VHDX holding `DISK` bytes. The BAT entry of the last
    present block is put back to 'not present' in the file; the real BAT sector
    is only in a log entry, together with a zero descriptor over 8 KiB of
    another present block."""
    d = bytearray(open(src, "rb").read())
    cur = vhdx_read_headers(src)
    log_len, log_off = struct.unpack("<IQ", cur[1][68:72] + cur[1][72:80])
    regions = vhdx_regions(bytes(d[192 << 10:(192 << 10) + 65536]))
    bat_off, _ = regions[R_BAT]
    meta_off, _ = regions[R_META]
    bs = struct.unpack("<I", vhdx_meta_item(d, meta_off, "caa16737-fa36-4d43-b3b6-33f0aa44e76b")[:4])[0]
    ratio = (1 << 23) * 512 // bs
    payload = -(-DISK // bs)

    def entry_at(b):
        return bat_off + (b // ratio * (ratio + 1) + b % ratio) * 8

    present = [b for b in range(payload) if struct.unpack_from("<Q", d, entry_at(b))[0] & 7 == 6]
    target, other = present[-1], present[0]
    sec_at = entry_at(target) // 4096 * 4096
    sector = bytes(d[sec_at:sec_at + 4096])  # the real BAT sector
    struct.pack_into("<Q", d, entry_at(target), 0)  # not present in the file
    zero_at = (struct.unpack_from("<Q", d, entry_at(other))[0] >> 20 << 20) + 4096 * 5
    lseq = 1
    entry = bytearray(4096 * 2)
    entry[0:4] = b"loge"
    lg = det_id("vhdx-log:" + tag)
    flen = len(d)
    struct.pack_into("<IIQI", entry, 8, len(entry), 0, lseq, 2)
    entry[32:48] = lg
    struct.pack_into("<QQ", entry, 48, flen // MIB * MIB, up(flen, MIB))
    struct.pack_into("<4s4s8sQQ", entry, 64, b"desc", sector[4092:], sector[:8], sec_at, lseq)
    struct.pack_into("<4sIQQQ", entry, 96, b"zero", 0, 8192, zero_at, lseq)
    ds = bytearray(4096)
    ds[0:4] = b"data"
    struct.pack_into("<I", ds, 4, lseq >> 32)
    ds[8:4092] = sector[8:4092]
    struct.pack_into("<I", ds, 4092, lseq & 0xFFFFFFFF)
    entry[4096:8192] = ds
    vhdx_crc_put(entry, 4)
    d[log_off:log_off + len(entry)] = entry
    # The header in the other slot, one sequence number up, with the log GUID.
    new = bytearray(cur[1])
    new[48:64] = lg
    struct.pack_into("<Q", new, 8, cur[0] + 1)
    vhdx_crc_put(new, 4)
    at = (128 << 10) if cur[2] == (64 << 10) else (64 << 10)
    d[at:at + 4096] = new
    open(out, "wb").write(d)
    raw = bytearray(read_raw(os.environ["VHDX_LOG_RAW"]))
    off = other * bs + 4096 * 5
    raw[off:off + 8192] = bytes(8192)
    print(hashlib.sha256(bytes(raw)).hexdigest())


# ---- VDI ---------------------------------------------------------------------------

def vdi_ids(path):
    with open(path, "rb") as f:
        h = f.read(512)
    return h[392:408], h[408:424]


def vdi_diff(out, parent_vdi, parent_raw, child_raw, tag):
    size, bs = DISK, MIB
    nblocks = -(-size // bs)
    parent, child = read_raw(parent_raw), read_raw(child_raw)
    pcreate, pmodify = vdi_ids(parent_vdi)
    off_blocks = 512
    off_data = off_blocks + up(nblocks * 4, 512)
    mapv = [0xFFFFFFFF] * nblocks
    body = bytearray()
    used = 0
    for b in range(nblocks):
        p, c = parent[b * bs:(b + 1) * bs].ljust(bs, b"\0"), child[b * bs:(b + 1) * bs].ljust(bs, b"\0")
        valid = min(bs, size - b * bs)
        if p[:valid] == c[:valid]:
            continue
        if not any(c[:valid]):
            mapv[b] = 0xFFFFFFFE
            continue
        mapv[b] = used
        used += 1
        body += c
    h = bytearray(512)
    h[0:40] = b"<<< Oracle VM VirtualBox Disk Image >>>\n"
    struct.pack_into("<II", h, 64, 0xBEDA107F, 0x00010001)
    struct.pack_into("<III", h, 72, 400, 4, 0)
    h[84:84 + 12] = b"rawfs fixture"[:12]
    struct.pack_into("<II", h, 340, off_blocks, off_data)
    struct.pack_into("<IIII", h, 348, size // 512 // 16 // 63 or 1, 16, 63, 512)
    struct.pack_into("<IQ", h, 364, 0, size)
    struct.pack_into("<IIII", h, 376, bs, 0, nblocks, used)
    h[392:408] = det_id("vdi-create:" + tag)
    h[408:424] = det_id("vdi-modify:" + tag)
    h[424:440] = pcreate
    h[440:456] = pmodify
    struct.pack_into("<IIII", h, 456, size // 512 // 16 // 63 or 1, 16, 63, 512)
    assert len(h) == 512
    with open(out, "wb") as f:
        f.write(h)
        f.write(b"".join(struct.pack("<I", e) for e in mapv).ljust(off_data - off_blocks, b"\0"))
        f.write(body)


def layers_judge(mnt, raw_path):
    """libvhdi shows every layer of a chain as its own file (vhdi1 .. vhdiN); the
    flattened disk takes each sector from one of them (libvhdi reads an explicit
    zero block of a differencing VHDX through the parent, so zeros pass too)."""
    layers = [open(os.path.join(mnt, f), "rb").read() for f in sorted(os.listdir(mnt))]
    want = read_raw(raw_path)
    for s in range(0, DISK, 512):
        sec = want[s:s + 512]
        if any(sec) and not any(l[s:s + 512] == sec for l in layers):
            sys.exit("sector %d is in no layer of libvhdi" % (s // 512))
    print("%d layers agree" % len(layers))


def main(a):
    cmd = a[1]
    if cmd == "tree":
        make_tree(a[2], a[3])
    elif cmd == "disk":
        make_disk(a[2], a[3], a[4], a[5])
    elif cmd == "vhd-diff":
        # out parent.vhd parent.raw child.raw tag locator...
        loc = []
        for spec in a[7:]:
            code, text = spec.split("=", 1)
            loc.append((code, text))
        vhd_diff(a[2], a[3], a[4], a[5], loc, a[6])
    elif cmd == "vhdx-diff":
        vhdx_build(a[2], a[5], a[6], a[3], a[4])
    elif cmd == "vhdx-4k":
        # out child.raw tag [parent.vhdx parent.raw]
        vhdx_build(a[2], a[3], a[4], a[5] if len(a) > 5 else None, a[6] if len(a) > 6 else None, 4096, 24 * MIB)
    elif cmd == "disk-4k":
        # raw.in raw.out: the first 24 MiB
        d = read_raw(a[2])[:24 * MIB]
        open(a[3], "wb").write(d)
        print(hashlib.sha256(d).hexdigest())
    elif cmd == "vdi-diff":
        vdi_diff(a[2], a[3], a[4], a[5], a[6])
    elif cmd == "vhdx-log":
        vhdx_log(a[2], a[3], a[4])
    elif cmd == "layers-judge":
        layers_judge(a[2], a[3])
    elif cmd == "vhd-nofooter":
        vhd_nofooter(a[2], a[3])
    else:
        sys.exit("unknown command " + cmd)


if __name__ == "__main__":
    main(sys.argv)
