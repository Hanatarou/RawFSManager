#!/usr/bin/env python3
"""Makes the XFS images of the deleted-file tests with the kernel: mkfs.xfs,
a loop mount, deterministic files, deletion the way a user does it.
V5 images can be made on any Linux host that mounts XFS V5; the V4 image
needs a kernel that still mounts V4 (the Linux VM of gen.sh).

Usage: gen_guest.py OUTDIR REPO [scenario ...]
Manifest lines (tab separated):
  gone  F  path  size  sha256  chunks   a file that was deleted (chunks: SHA-256 of each 64 KiB)
  gone  D  path                   a folder that was deleted
  kept  F  path  size  sha256     a file still on the volume
  open  F  path  size  sha256     a file deleted while it was still open
"""
import hashlib
import os
import shutil
import subprocess
import sys
import time

OUT, REPO = sys.argv[1], sys.argv[2]
sys.path.insert(0, os.path.join(REPO, "tools", "base"))
from data import blob  # noqa: E402

W = "/tmp/uxfs"
MNT = W + "/mnt-" + "-".join(sys.argv[3:])  # one per process: gen.sh runs them side by side


def chunks(data):
    """SHA-256 of every 64 KiB, comma separated: tests compare what comes
    out of a file whose size had to be estimated piece by piece."""
    return ",".join(hashlib.sha256(data[i:i + 65536]).hexdigest() for i in range(0, len(data), 65536))


def run(*a, check=True):
    r = subprocess.run(a, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if check and r.returncode:
        raise RuntimeError(f"{a}: {r.stdout.decode()[-300:]}")
    return r.stdout.decode()


class Img:
    def __init__(self, name, mkfs=(), mib=300):
        self.name = name
        self.path = f"{W}/{name}.img"
        self.rows = []
        os.makedirs(MNT, exist_ok=True)
        with open(self.path, "wb") as f:
            f.truncate(mib << 20)
        run("mkfs.xfs", "-q", "-f", *mkfs, self.path)
        self.mount()

    def mount(self):
        run("mount", "-o", "loop,nouuid", self.path, MNT)

    def umount(self):
        run("umount", MNT)

    def remount(self):
        """Inodes and blocks reach their home places before the deletion."""
        run("sync", "-f", MNT)
        self.umount()
        self.mount()

    def p(self, rel):
        return os.path.join(MNT, rel)

    def put(self, rel, seed, n, keep=False):
        os.makedirs(os.path.dirname(self.p(rel)), exist_ok=True)
        data = blob(seed, n)
        with open(self.p(rel), "wb") as f:
            f.write(data)
        self.rows.append(("kept" if keep else "gone", "F", rel, n, hashlib.sha256(data).hexdigest(), chunks(data)))
        return data

    def sparse(self, rel):
        os.makedirs(os.path.dirname(self.p(rel)), exist_ok=True)
        a, b = blob(rel + "a", 8192), blob(rel + "b", 5000)
        size = 9 << 20
        with open(self.p(rel), "wb") as f:
            f.seek(1 << 20)
            f.write(a)
            f.seek(5 << 20)
            f.write(b)
            f.truncate(size)
        body = bytes(1 << 20) + a + bytes((5 << 20) - (1 << 20) - 8192) + b + bytes(size - (5 << 20) - 5000)
        self.rows.append(("gone", "F", rel, size, hashlib.sha256(body).hexdigest(), chunks(body)))

    def fragmented(self, rel, seed, pieces):
        """A file whose blocks alternate with another file's: many extents."""
        other = rel + ".gap"
        data = blob(seed, pieces * 4096)
        with open(self.p(rel), "wb") as f, open(self.p(other), "wb") as g:
            for i in range(pieces):
                f.write(data[i * 4096:(i + 1) * 4096])
                f.flush()
                os.fsync(f.fileno())
                g.write(b"x" * 4096)
                g.flush()
                os.fsync(g.fileno())
        self.rows.append(("gone", "F", rel, len(data), hashlib.sha256(data).hexdigest(), chunks(data)))
        self.rows.append(("kept", "F", other, pieces * 4096, hashlib.sha256(b"x" * 4096 * pieces).hexdigest(), ""))

    def rm(self, rel, folder=False):
        if folder:
            shutil.rmtree(self.p(rel))
        else:
            os.unlink(self.p(rel))

    def finish(self, mid=None):
        """Unmounts (the log keeps the last transactions) and stores the
        image and the manifest; `mid` runs on the unmounted image."""
        run("sync", "-f", MNT)
        self.umount()
        if mid:
            mid(self.path)
        chk = run("xfs_repair", "-n", self.path, check=False)
        print(self.name, "xfs_repair -n:", "clean" if "would" not in chk.lower() or "no modify" in chk.lower() else chk[-200:])
        # Sparse copy: the images are mostly holes.
        subprocess.run(["cp", "--sparse=always", self.path, f"{OUT}/{self.name}.img"], check=True)
        with open(f"{OUT}/{self.name}.manifest", "w") as f:
            for r in self.rows:
                f.write("\t".join(str(x) for x in r) + "\n")


def tree(img):
    img.put("docs/note.txt", "note", 100)
    img.put("docs/block.bin", "blk", 4096)
    img.put("docs/medium.bin", "med", 300_000)
    img.put("docs/big.bin", "big", 5 * 1024 * 1024 + 123)
    img.sparse("docs/sparse.bin")
    img.fragmented("docs/frag.bin", "frag", 300)
    img.put("tree/a/b/deep.txt", "deep", 7000)
    img.put("tree/a/mid.txt", "mid", 20000)
    img.put("tree/top.txt", "top", 900)
    img.put("keep/live1.bin", "live1", 123456, keep=True)
    img.put("keep/live2.txt", "live2", 50, keep=True)


def drop_tree(img):
    for rel in ("docs/note.txt", "docs/block.bin", "docs/medium.bin", "docs/big.bin",
                "docs/sparse.bin", "docs/frag.bin"):
        img.rm(rel)
    img.rm("tree", folder=True)
    for d in ("tree/a/b", "tree/a", "tree"):
        img.rows.append(("gone", "D", d, 0, ""))


def clear_log(path):
    """Zeroes the internal log: the kernel and xfs_repair see an empty log, so
    only what the volume itself keeps is left to find. (xfs_repair -L would
    rebuild the free-space trees over the blocks just freed.)"""
    sb = run("xfs_db", "-r", "-c", "sb 0", "-c", "print logstart logblocks blocksize", path)
    v = {k.strip(): int(x) for k, x in (l.split("=") for l in sb.splitlines() if "=" in l)}
    daddr = int(run("xfs_db", "-r", "-c", f"convert fsblock {v['logstart']} daddr", path).split("(")[0].split()[-1], 0)
    with open(path, "r+b") as f:
        f.seek(daddr * 512)
        f.write(bytes(v["logblocks"] * v["blocksize"]))


def scenario_v5_log():
    """Created, flushed, deleted, unmounted: the log still holds the older
    inode copies."""
    img = Img("undel-xfs-v5-log")
    tree(img)
    img.remount()
    drop_tree(img)
    img.finish()


def scenario_v5_bare():
    """The same with the log cleared: freed inodes and stale names only."""
    img = Img("undel-xfs-v5-bare")
    tree(img)
    img.remount()
    drop_tree(img)
    img.finish(mid=clear_log)


def scenario_v5_small():
    """Small allocation groups, no reverse-map or reflink trees (the judge
    walks every live inode instead), a many-extent file."""
    img = Img("undel-xfs-v5-small", ("-d", "agcount=12", "-m", "rmapbt=0,reflink=0"), mib=1024)
    tree(img)
    img.remount()
    drop_tree(img)
    img.finish(mid=clear_log)


def scenario_v5_over():
    """Deleted, then one large file takes the freed blocks (and one freed
    inode): the deleted files that keep an inode have their blocks reused."""
    img = Img("undel-xfs-v5-over", mib=300)
    for i in range(4):
        img.put(f"docs/old{i}.bin", f"o{i}", 6 * 1024 * 1024 + i)
    img.put("docs/old-small.txt", "o2", 5000)
    img.put("keep/live.bin", "ol", 300000, keep=True)
    os.makedirs(img.p("fill"))  # the filler takes one freed inode, not two
    img.remount()
    for i in range(4):
        img.rm(f"docs/old{i}.bin")
    img.rm("docs/old-small.txt")
    run("sync", "-f", MNT)
    st = os.statvfs(MNT)  # all the free space but a little: the freed blocks are taken
    img.put("fill/filler.bin", "filler", st.f_bavail * st.f_frsize - (4 << 20), keep=True)
    img.finish(mid=clear_log)


def scenario_v5_many():
    """Many small files in a block directory, a short-form folder that loses
    one entry, and a removed folder."""
    img = Img("undel-xfs-v5-many")
    for i in range(150):
        img.put(f"small/f{i:03}.txt", f"s{i}", 40 + i * 13, keep=(i % 3 != 0))
    for i in range(4):
        img.put(f"sf/s{i}.txt", f"sf{i}", 300 + i, keep=(i != 3))
    for i in range(20):
        img.put(f"gone-dir/g{i:02}.txt", f"g{i}", 200 + i * 31)
    img.remount()
    for i in range(0, 150, 3):
        img.rm(f"small/f{i:03}.txt")
    img.rm("sf/s3.txt")
    img.rm("gone-dir", folder=True)
    img.rows.append(("gone", "D", "gone-dir", 0, ""))
    img.finish(mid=clear_log)


def scenario_v5_reflink():
    """A file deleted while a reflink copy still shares its blocks."""
    img = Img("undel-xfs-v5-reflink")
    img.put("r/orig.bin", "ro", 2 * 1024 * 1024)
    run("cp", "--reflink=always", img.p("r/orig.bin"), img.p("r/copy.bin"))
    img.rows.append(("kept", "F", "r/copy.bin") + img.rows[0][3:])
    img.remount()
    time.sleep(2)  # the copy is older than the deletion by whole seconds
    img.rm("r/orig.bin")
    img.finish(mid=clear_log)


def scenario_v5_open():
    """Deleted while open: still on the unlinked list of its group. The image
    is copied while the volume is frozen."""
    img = Img("undel-xfs-v5-open")
    img.put("o/open.bin", "op", 150000)
    img.put("keep/live.txt", "ol", 10, keep=True)
    run("sync", "-f", MNT)
    f = open(img.p("o/open.bin"), "rb")
    img.rm("o/open.bin")
    row = img.rows.pop(0)
    img.rows.append(("open",) + row[1:])
    run("xfs_freeze", "-f", MNT)
    subprocess.run(["cp", "--sparse=always", img.path, f"{OUT}/{img.name}.img"], check=True)
    run("xfs_freeze", "-u", MNT)
    f.close()
    img.umount()
    with open(f"{OUT}/{img.name}.manifest", "w") as m:
        for r in img.rows:
            m.write("\t".join(str(x) for x in r) + "\n")


def scenario_v4():
    """A V4 volume (no checksums, 256-byte inodes)."""
    img = Img("undel-xfs-v4", ("-m", "crc=0", "-n", "ftype=1"))
    img.put("docs/note.txt", "note", 100)
    img.put("docs/medium.bin", "med", 300_000)
    img.put("docs/big.bin", "big", 3 * 1024 * 1024 + 123)
    img.put("tree/a/deep.txt", "deep", 7000)
    img.put("tree/top.txt", "top", 900)
    img.put("keep/live.txt", "live", 5000, keep=True)
    img.remount()
    for rel in ("docs/note.txt", "docs/medium.bin", "docs/big.bin"):
        img.rm(rel)
    img.rm("tree", folder=True)
    for d in ("tree/a", "tree"):
        img.rows.append(("gone", "D", d, 0, ""))
    img.finish()


def scenario_v4_bare():
    img = Img("undel-xfs-v4-bare", ("-m", "crc=0", "-n", "ftype=1"))
    img.put("docs/note.txt", "note", 100)
    img.put("docs/medium.bin", "med", 300_000)
    img.put("tree/a/deep.txt", "deep", 7000)
    img.put("keep/live.txt", "live", 5000, keep=True)
    img.remount()
    img.rm("docs/note.txt")
    img.rm("docs/medium.bin")
    img.rm("tree", folder=True)
    for d in ("tree/a", "tree"):
        img.rows.append(("gone", "D", d, 0, ""))
    img.finish(mid=clear_log)


def main():
    os.makedirs(W, exist_ok=True)
    os.makedirs(OUT, exist_ok=True)
    run("modprobe", "xfs", check=False)
    every = [v for k, v in globals().items() if k.startswith("scenario_")]
    failed = False
    for s in every:
        name = s.__name__[9:]
        if sys.argv[3:] and name not in sys.argv[3:]:
            continue
        print("scenario", name, flush=True)
        try:
            s()
        except Exception as e:  # keep going: the next scenario may work
            print("failed:", e, flush=True)
            run("umount", MNT, check=False)
            failed = True
    sys.exit(1 if failed else 0)


main()
