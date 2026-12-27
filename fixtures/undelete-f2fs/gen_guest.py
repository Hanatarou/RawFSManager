#!/usr/bin/env python3
"""Runs inside the Linux VM, as root (see gen.sh). For each scenario it makes
an F2FS image with the kernel, fills it with deterministic files, deletes
some of them the way a user would and writes the image plus a manifest.

Usage: gen_guest.py OUTDIR REPO
Manifest lines (tab separated), one per object that was deleted or kept:
  gone  F  path  size  sha256      a file that was deleted
  gone  D  path                    a folder that was deleted
  kept  F  path  size  sha256      a file still on the volume
"""
import fcntl
import hashlib
import os
import shutil
import struct
import subprocess
import sys

OUT, REPO = sys.argv[1], sys.argv[2]
sys.path.insert(0, os.path.join(REPO, "tools", "base"))
from data import blob  # noqa: E402

W = "/tmp/uf2fs"
MNT = W + "/mnt-" + "-".join(sys.argv[3:])  # one per process: gen.sh runs them side by side
FEATURES = "extra_attr,inode_checksum,sb_checksum,flexible_inline_xattr,inode_crtime,lost_found"


def run(*a, check=True):
    return subprocess.run(a, check=check, stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout.decode()


class Img:
    def __init__(self, name, mib, mkfs_args=(), mount_opts="loop"):
        self.name = name
        self.path = f"{W}/{name}.img"
        self.manifest = []
        shutil.rmtree(MNT, ignore_errors=True)
        os.makedirs(MNT)
        with open(self.path, "wb") as f:
            f.truncate(mib << 20)
        run("mkfs.f2fs", "-q", "-f", "-O", FEATURES, *mkfs_args, self.path)
        self.opts = mount_opts
        run("mount", "-o", self.opts, self.path, MNT)

    def p(self, rel):
        return os.path.join(MNT, rel)

    def put(self, rel, seed, n, keep=False):
        os.makedirs(os.path.dirname(self.p(rel)), exist_ok=True)
        data = blob(seed, n)
        with open(self.p(rel), "wb") as f:
            f.write(data)
        self.manifest.append(("kept" if keep else "gone", "F", rel, n, hashlib.sha256(data).hexdigest()))

    def sparse(self, rel, keep=False):
        """Holes at the start, in the middle and at the end."""
        os.makedirs(os.path.dirname(self.p(rel)), exist_ok=True)
        a, b = blob(rel + "a", 8192), blob(rel + "b", 5000)
        size = 9 << 20
        with open(self.p(rel), "wb") as f:
            f.seek(1 << 20)
            f.write(a)
            f.seek(5 << 20)
            f.write(b)
            f.truncate(size)
        h = hashlib.sha256()
        h.update(bytes(1 << 20) + a + bytes((5 << 20) - (1 << 20) - 8192) + b + bytes(size - (5 << 20) - 5000))
        self.manifest.append(("kept" if keep else "gone", "F", rel, size, h.hexdigest()))

    def remount(self):
        """Makes the inodes and nodes reach their home blocks first."""
        run("sync", "-f", MNT)
        run("umount", MNT)
        run("mount", "-o", self.opts, self.path, MNT)

    def delete(self, rel, folder=False):
        if folder:
            shutil.rmtree(self.p(rel))
        else:
            os.unlink(self.p(rel))

    def done(self, live=False, hold=None):
        """Syncs and unmounts (the unmount makes two more checkpoints). With
        `live`, the image is copied while it is still mounted, right after
        the checkpoint of the sync; `hold` is a file kept open until then."""
        run("sync", "-f", MNT)
        if live:
            shutil.copy(self.path, f"{OUT}/{self.name}.img")
        if hold:
            hold.close()
        run("umount", MNT)
        fsck = run("fsck.f2fs", "-f", "--dry-run", self.path, check=False)
        print(self.name, "fsck:", fsck.strip().splitlines()[-1] if fsck.strip() else "no output")
        if not live:
            shutil.copy(self.path, f"{OUT}/{self.name}.img")
        with open(f"{OUT}/{self.name}.manifest", "w") as f:
            for row in self.manifest:
                f.write("\t".join(str(x) for x in row) + "\n")


def tree(img):
    """The files every scenario deletes: small (inline), one block, a few
    blocks, many blocks (direct nodes), a file past the direct nodes
    (indirect nodes) and a sparse one; two folders; live neighbours."""
    img.put("docs/note.txt", "note", 100)
    img.put("docs/inline-max.txt", "inl", 3400)
    img.put("docs/block.bin", "blk", 4096)
    img.put("docs/medium.bin", "med", 300_000)
    img.put("docs/big.bin", "big", 5 * 1024 * 1024 + 123)
    img.put("docs/huge.bin", "huge", 13 * 1024 * 1024 + 77)
    img.sparse("docs/sparse.bin")
    img.put("tree/a/b/deep.txt", "deep", 7000)
    img.put("tree/a/mid.txt", "mid", 20000)
    img.put("tree/top.txt", "top", 900)
    img.put("keep/live1.bin", "live1", 123456, keep=True)
    img.put("keep/live2.txt", "live2", 50, keep=True)


def delete_tree(img):
    for rel in ("docs/note.txt", "docs/inline-max.txt", "docs/block.bin", "docs/medium.bin",
                "docs/big.bin", "docs/huge.bin", "docs/sparse.bin"):
        img.delete(rel)
    img.delete("tree", folder=True)
    img.manifest.append(("gone", "D", "tree/a/b", 0, ""))
    img.manifest.append(("gone", "D", "tree/a", 0, ""))
    img.manifest.append(("gone", "D", "tree", 0, ""))


def scenario_clean():
    """Everything deleted, then nothing written. The image is copied after
    the one checkpoint that follows the deletion, so the older pack still
    has the files."""
    img = Img("undel-f2fs-clean", 128)
    tree(img)
    img.remount()
    delete_tree(img)
    img.done(live=True)


def scenario_nosync():
    """Created and deleted inside one checkpoint interval is not kept by
    F2FS at all; here the creation is synced, the deletion is too."""
    img = Img("undel-f2fs-onecp", 128)
    img.put("only/a.txt", "oa", 6000)
    img.put("only/b.bin", "ob", 90000)
    img.put("keep/live.txt", "ol", 10, keep=True)
    img.delete("only/a.txt")
    img.delete("only/b.bin")
    img.done()


def scenario_over():
    """Deleted, then a large file is written: the blocks of the deleted
    files are used again."""
    img = Img("undel-f2fs-over", 96)
    img.put("docs/old1.bin", "o1", 6 * 1024 * 1024)
    img.put("docs/old2.bin", "o2", 6 * 1024 * 1024)
    img.put("docs/old3.txt", "o3", 700)
    img.put("keep/live.bin", "ol", 300000, keep=True)
    img.remount()
    for r in ("docs/old1.bin", "docs/old2.bin", "docs/old3.txt"):
        img.delete(r)
    run("sync", "-f", MNT)
    n = int(shutil.disk_usage(MNT).free * 0.95)
    while True:
        try:
            img.put("fill/filler.bin", "filler", n, keep=True)
            break
        except OSError:
            os.unlink(img.p("fill/filler.bin"))
            n = n * 9 // 10
    img.done()


def scenario_many():
    """Many small files (inline data), some deleted from a live folder (their
    entries are unlinked), then a whole folder removed."""
    img = Img("undel-f2fs-many", 128)
    for i in range(120):
        img.put(f"small/f{i:03}.txt", f"s{i}", 40 + i * 13, keep=(i % 3 != 0))
    for i in range(30):
        img.put(f"gone-dir/g{i:02}.txt", f"g{i}", 200 + i * 31)
    img.remount()
    for i in range(0, 120, 3):
        img.delete(f"small/f{i:03}.txt")
    img.delete("gone-dir", folder=True)
    img.manifest.append(("gone", "D", "gone-dir", 0, ""))
    img.done()


def scenario_comp():
    img = Img("undel-f2fs-comp", 128, ("-O", "compression",), "loop,compress_algorithm=zstd,compress_extension=*")
    run("chattr", "+c", img.p("."), check=False)
    img.put("c/text1.txt", "c1", 400_000)
    img.put("c/text2.txt", "c2", 2_000_000)
    img.put("c/keep.txt", "ck", 100000, keep=True)
    img.remount()
    img.delete("c/text1.txt")
    img.delete("c/text2.txt")
    img.done()


def scenario_enc():
    img = Img("undel-f2fs-enc", 64, ("-O", "encrypt",))
    key = hashlib.sha512(b"rawfs-undelete-test").digest()
    fd = os.open(MNT, os.O_RDONLY | os.O_DIRECTORY)
    spec = struct.pack("<II", 2, 0) + bytes(32)
    arg = bytearray(spec + struct.pack("<II", len(key), 0) + bytes(32) + key)
    fcntl.ioctl(fd, 0xC0506617, arg, True)
    ident = bytes(arg[8:24])
    os.close(fd)
    os.makedirs(img.p("vault"))
    fd = os.open(img.p("vault"), os.O_RDONLY | os.O_DIRECTORY)
    fcntl.ioctl(fd, 0x800C6613, struct.pack("<BBBBB3s16s", 2, 1, 4, 0, 0, bytes(3), ident))
    os.close(fd)
    img.put("vault/secret.bin", "sec", 50000)
    img.put("vault/small.txt", "sm", 80)
    img.put("keep/live.txt", "el", 10, keep=True)
    img.remount()
    # The key is only in the kernel for this mount; deleting needs no key.
    fd = os.open(MNT, os.O_RDONLY | os.O_DIRECTORY)
    fcntl.ioctl(fd, 0xC0506617, bytearray(spec + struct.pack("<II", len(key), 0) + bytes(32) + key), True)
    os.close(fd)
    img.delete("vault/secret.bin")
    img.delete("vault/small.txt")
    img.done()


def scenario_orphan():
    """A file deleted while open: it is on the orphan list of the checkpoint
    and still has all its data. The image is copied while it is mounted,
    right after the checkpoint."""
    img = Img("undel-f2fs-orphan", 64)
    img.put("o/open.bin", "op", 120000)
    img.put("keep/live.txt", "ol", 10, keep=True)
    run("sync", "-f", MNT)
    f = open(img.p("o/open.bin"), "rb")
    img.delete("o/open.bin")
    row = img.manifest.pop(0)
    img.manifest.append(("orphan",) + row[1:])
    img.done(live=True, hold=f)


def scenario_oldcp():
    """Two files removed after the last unmount, one checkpoint after that:
    the pack before it still lists them in its NAT. The image is copied
    while mounted."""
    img = Img("undel-f2fs-oldcp", 64)
    img.put("o/one.bin", "one", 200_000)
    img.put("o/two.txt", "two", 3000)
    img.put("keep/live.txt", "ol", 10, keep=True)
    img.remount()
    img.delete("o/one.bin")
    img.delete("o/two.txt")
    img.done(live=True)


def scenario_sync2():
    """The same, but the image is taken after the unmount, which makes two
    more checkpoints: neither pack has the files any more."""
    img = Img("undel-f2fs-sync2", 128)
    tree(img)
    img.remount()
    delete_tree(img)
    img.done()


def main():
    os.makedirs(W, exist_ok=True)
    os.makedirs(OUT, exist_ok=True)
    run("modprobe", "f2fs", check=False)
    every = (scenario_clean, scenario_oldcp, scenario_sync2, scenario_nosync, scenario_over, scenario_many, scenario_comp, scenario_enc, scenario_orphan)
    failed = False
    for s in every:
        if sys.argv[3:] and s.__name__[9:] not in sys.argv[3:]:
            continue
        print("scenario", s.__name__)
        try:
            s()
        except subprocess.CalledProcessError as e:
            print("failed:", e.cmd, e.stdout.decode()[-400:])
            run("umount", MNT, check=False)
            failed = True
    sys.exit(1 if failed else 0)


main()
