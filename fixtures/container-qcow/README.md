# container-qcow fixtures

Disk images for the QCOW2 and VMDK container engines. Every image holds a
real 16 MiB ext4 filesystem (mke2fs -d) built from one of three small trees
(t0, t1, t2; their file lists are in `t*.manifest`).

* `qcow2-images.tar.xz` and `vmdk-images.tar.xz` hold the images plus a
  `<family>-images.tsv` (name, tree, SHA-256 of the whole virtual disk, note).
  The note says whether `qemu-img` is the judge (`judge`), cannot read the
  image (`nojudge`) or must refuse it (`refuse`).
* `gen.sh qcow2|vmdk|all` makes everything once with `qemu-img`;
  `handmade.py` builds the VMDK flavours `qemu-img` cannot write (vmfs,
  vmfsSparse, seSparse, footer at the end, mixed and read-only extents,
  hostile paths, change tracking).
* `MANIFEST.sha256` lists the SHA-256 of every packed archive.

Tests only extract the archives; nothing here is generated at test time.
