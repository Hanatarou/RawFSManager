# manifest.py DIR OUT — one line per entry: path type mode uid gid size nlink
# sha256|target xattrs(name=sha256,...). Paths are relative to DIR.
import hashlib, os, stat, sys
root, out = sys.argv[1], sys.argv[2]
lines = []
for dp, dns, fns in os.walk(root):
    dns[:] = [d for d in dns if d != ".zfs"]
    for n in sorted(dns + fns):
        p = os.path.join(dp, n); rel = os.path.relpath(p, root)
        st = os.lstat(p)
        if stat.S_ISLNK(st.st_mode): t, h = "l", os.readlink(p).encode().hex()
        elif stat.S_ISDIR(st.st_mode): t, h = "d", "-"
        else:
            t = "f"; hh = hashlib.sha256()
            with open(p, "rb") as f:
                for c in iter(lambda: f.read(1 << 20), b""): hh.update(c)
            h = hh.hexdigest()
        xs = []
        try:
            if not hasattr(os, "listxattr"): raise OSError()
            for x in sorted(os.listxattr(p, follow_symlinks=False)):
                if x.startswith("system."): continue
                v = os.getxattr(p, x, follow_symlinks=False)
                xs.append("%s=%s" % (x, hashlib.sha256(v).hexdigest()))
        except OSError: pass
        size = st.st_size if t != "d" else 0
        lines.append("\t".join([rel.encode().hex(), t, "%o" % stat.S_IMODE(st.st_mode),
            str(st.st_uid), str(st.st_gid), str(size), str(st.st_nlink), h, ",".join(xs) or "-"]))
with open(out, "w") as f: f.write("\n".join(sorted(lines)) + "\n")
