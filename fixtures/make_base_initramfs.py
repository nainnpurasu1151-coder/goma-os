#!/usr/bin/env python3
"""Alpine minirootfs (tar.gz) からベース initramfs (newc cpio.gz) を作る。

P2 で使った fixtures/initramfs.cpio.gz の再生成用スクリプト。
minirootfs の中身をそのまま cpio 化し、プレースホルダの /init を追加する
（/init の実体は make_initramfs_p3.py が差し替える）。

使い方: python3 make_base_initramfs.py <minirootfs.tar.gz> <出力.cpio.gz>
"""

import gzip
import sys
import tarfile


def emit_newc(entries) -> bytes:
    out = bytearray()
    ino = 1
    for name, mode, uid, gid, rdevmaj, rdevmin, body in entries:
        nameb = name.encode() + b"\0"
        fields = [ino, mode, uid, gid, 1, 0, len(body), 0, 0,
                  rdevmaj, rdevmin, len(nameb), 0]
        ino += 1
        hdr = b"070701" + b"".join(b"%08x" % v for v in fields)
        out += hdr + nameb
        while len(out) % 4:
            out.append(0)
        out += body
        while len(out) % 4:
            out.append(0)
    nameb = b"TRAILER!!!\0"
    fields = [ino, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(nameb), 0]
    out += b"070701" + b"".join(b"%08x" % v for v in fields) + nameb
    while len(out) % 4:
        out.append(0)
    return bytes(out)


def main():
    src, out_path = sys.argv[1], sys.argv[2]
    entries = []
    with tarfile.open(src, "r:gz") as tf:
        for m in tf.getmembers():
            name = m.name
            if name.startswith("./"):
                name = name[2:]
            if not name or name == ".":
                continue
            if m.isdir():
                entries.append([name, 0o040000 | m.mode, m.uid, m.gid,
                                0, 0, b""])
            elif m.issym():
                entries.append([name, 0o120000 | m.mode, m.uid, m.gid,
                                0, 0, m.linkname.encode()])
            elif m.isreg():
                body = tf.extractfile(m).read()
                entries.append([name, 0o100000 | m.mode, m.uid, m.gid,
                                0, 0, body])
            elif m.ischr() or m.isblk():
                kind = 0o020000 if m.ischr() else 0o060000
                entries.append([name, kind | m.mode, m.uid, m.gid,
                                m.devmajor, m.devminor, b""])
            elif m.isfifo():
                entries.append([name, 0o010000 | m.mode, m.uid, m.gid,
                                0, 0, b""])
            else:
                raise SystemExit(f"unsupported tar member type: {m.name}")
    # /init プレースホルダ（make_initramfs_p3.py が実体に差し替える）
    entries.append(["init", 0o100755, 0, 0, 0, 0,
                    b"#!/bin/sh\necho BASE_INIT_PLACEHOLDER\n"])
    raw = emit_newc(entries)
    with open(out_path, "wb") as fh:
        fh.write(gzip.compress(raw, compresslevel=6, mtime=0))
    print(f"wrote {out_path}: {len(entries)} entries, "
          f"{len(raw)} bytes raw")


if __name__ == "__main__":
    main()
