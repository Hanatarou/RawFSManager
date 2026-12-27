# Runs on Linux with genromfs: builds a RomFS image from a small tree.
# Output: romfs-a.img, romfs-a.manifest (path hex, size, sha256), romfs-a.dirs
# in $OUT, else ${RAWFS_FIXTURES_OUT:-target/images}.
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"
set -e
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/make_test_images_common.sh"
recipe_out "${OUT:-}"
export BASE_TOOLS="${BASE_TOOLS:-$HERE/base}" PYTHONDONTWRITEBYTECODE=1
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
mkdir -p "$T/Docs/Sub" "$T/bin"
python3 - "$T" <<'PY'
import os,sys
sys.path.insert(0, os.environ["BASE_TOOLS"])
from data import blob
t=sys.argv[1]
def w(p,n): open(os.path.join(t,p),'wb').write(blob("romfs:"+p,n))
w('Docs/readme.txt',5000); w('Docs/Sub/deep.bin',123456); w('zero.bin',0); w('one.bin',1)
w('bin/tool',2048); os.chmod(os.path.join(t,'bin/tool'),0o755)
os.symlink('Docs/readme.txt',os.path.join(t,'link'))
PY
genromfs -f "$OUT/romfs-a.img" -d "$T" -V RomA
python3 - "$T" "$OUT/romfs-a" <<'PY'
import os,sys,hashlib
root=os.fsencode(sys.argv[1]); out=sys.argv[2]
files=[];dirs=[]
for d,ds,fs in os.walk(root):
    for x in ds: dirs.append(os.path.relpath(os.path.join(d,x),root))
    for x in fs:
        p=os.path.join(d,x)
        if os.path.islink(p): continue
        data=open(p,'rb').read()
        files.append((os.path.relpath(p,root),len(data),hashlib.sha256(data).hexdigest()))
with open(out+'.manifest','w') as f:
    for p,n,h in sorted(files): f.write('%s\t%d\t%s\n'%(p.hex(),n,h))
with open(out+'.dirs','w') as f:
    for p in sorted(dirs): f.write(p.hex()+'\n')
PY
echo done
