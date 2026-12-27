# fill.py DIR KIND — deterministic content. KIND: full, small, comp.
import os, random, sys
sys.path.insert(0, "@TOOLS@")
from data import blob as cblob
root, kind = sys.argv[1], sys.argv[2]
def blob(n, seed):
    return random.Random(seed).randbytes(n)
def text(n):
    out, i, size = [], 0, 0
    while size < n:
        out.append(("line %d of a file that compresses well\n" % i).encode()); i += 1
        size += len(out[-1])
    return b"".join(out)[:n]
def setx(p, n, v):
    if not hasattr(os, "setxattr"): raise OSError("no xattrs here")
    os.setxattr(p, n, v)
def w(p, data):
    os.makedirs(os.path.dirname(os.path.join(root, p)) or root, exist_ok=True)
    with open(os.path.join(root, p), "wb") as f: f.write(data)
if kind in ("full", "small"):
    w("tiny.txt", b"hello\n")
    w("empty", b"")
    w("text.txt", text(300_000))
    w("noise.bin", blob(700_000, 1))
    w("Documentos/anotacoes.txt", "Reunião 11/12: aprovar orçamento\n".encode())
    w("Documentos/contrato.pdf", blob(313_000, 2))
    os.makedirs(os.path.join(root, "vazia"), exist_ok=True)
    os.symlink("tiny.txt", os.path.join(root, "link-short"))
    os.symlink("/" + "x" * 200 + "/" + "y" * 300, os.path.join(root, "link-long"))
    os.link(os.path.join(root, "tiny.txt"), os.path.join(root, "hard-tiny"))
    os.makedirs(os.path.join(root, "few"), exist_ok=True)
    for i in range(10):
        w("few/f%d" % i, ("%d\n" % i).encode() * (i * 7))
    w("few/" + "n" * 200, b"long name\n")
    w("unicode/ação-日本語-ü.txt", "olá\n".encode())
    os.chmod(os.path.join(root, "few/f3"), 0o4751)
    os.chown(os.path.join(root, "few/f4"), 1234, 5678)
    with open(os.path.join(root, "sparse.bin"), "wb") as f:
        f.seek(5_000_000); f.write(b"middle"); f.seek(20_000_000); f.write(b"tail")
    with open(os.path.join(root, "holes.bin"), "wb") as f:
        for i in range(0, 4_000_000, 1_000_000):
            f.seek(i); f.write(blob(131072, i))
    for name, val in [("user.small", b"value"), ("user.empty", b""),
                      ("user.mid", blob(3000, 9)), ("trusted.t", b"trust")]:
        try: setx(os.path.join(root, "tiny.txt"), name, val)
        except OSError as e: print("xattr", name, e)
    try: setx(os.path.join(root, "few"), "user.dir", b"on a folder")
    except OSError as e: print("xattr dir", e)
if kind == "full":
    w("big/random-20m.bin", cblob("zfs-big", 20_000_000))
    w("big/text-3m.txt", text(3_000_000))
    os.makedirs(os.path.join(root, "many"), exist_ok=True)
    for i in range(3000):
        w("many/entry-%05d.txt" % i, ("%d\n" % i).encode())
    for i in range(40):
        try: setx(os.path.join(root, "noise.bin"), "user.x%02d" % i, blob(200, i))
        except OSError as e: print("xattr", i, e); break
    try: setx(os.path.join(root, "text.txt"), "user.huge", blob(70_000, 5))
    except OSError as e: print("huge xattr", e)
if kind == "comp":
    w("text.txt", text(400_000))
    w("noise.bin", blob(200_000, 4))
    w("zeros.bin", bytes(300_000))
    w("tiny.txt", b"tiny\n")
    w("mixed.bin", text(100_000) + blob(100_000, 5) + bytes(100_000))
