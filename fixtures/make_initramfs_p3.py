#!/usr/bin/env python3
"""P3用 initramfs を構築する。

ベースは P2 の initramfs.cpio.gz（Alpine minirootfs + /init）。
そこへ linux-virt 6.6.142-r0 パッケージから取り出したカーネルモジュール
（virtio-mmio / virtio-input / evdev / simpledrm とその依存閉包、.ko.gz を
展開したもの）を /lib/modules/6.6.142-0-virt/ に追加し、/init を
「モジュールを依存順に insmod してからシェルを exec する」版に差し替える。

使い方:
  python3 make_initramfs_p3.py <モジュールステージングDir> <出力.cpio.gz>

ステージングDir の中身は lib/modules/6.6.142-0-virt/... の形。
モジュール一覧はこのスクリプト内の INSMOD_ORDER が正（modules.dep の
依存閉包を依存順に並べたもの）。
"""

import gzip
import os
import sys

REL = "6.6.142-0-virt"
MODROOT = f"lib/modules/{REL}"

# modules.dep から求めた依存閉包を依存順（依存される側が先）に並べたもの。
INSMOD_ORDER = [
    "kernel/drivers/virtio/virtio_mmio.ko",
    "kernel/drivers/virtio/virtio_input.ko",
    "kernel/drivers/input/evdev.ko",
    "kernel/drivers/i2c/i2c-core.ko",
    "kernel/drivers/gpu/drm/drm_panel_orientation_quirks.ko",
    "kernel/drivers/video/backlight/backlight.ko",
    "kernel/drivers/gpu/drm/drm.ko",
    "kernel/drivers/gpu/drm/drm_shmem_helper.ko",
    "kernel/drivers/video/fbdev/core/syscopyarea.ko",
    "kernel/drivers/video/fbdev/core/sysfillrect.ko",
    "kernel/drivers/video/fbdev/core/sysimgblt.ko",
    "kernel/drivers/video/fbdev/core/fb_sys_fops.ko",
    "kernel/drivers/video/fbdev/core/fb_io_fops.ko",
    "kernel/drivers/video/fbdev/core/fb.ko",
    "kernel/drivers/gpu/drm/drm_kms_helper.ko",
    "kernel/drivers/gpu/drm/tiny/simpledrm.ko",
]

# modules.dep（依存閉包分のみ、.ko 名に書き換え済み）。
# カーネルの request_module で呼ばれた busybox modprobe が依存解決に使う。
MODULES_DEP = """kernel/drivers/virtio/virtio_mmio.ko:
kernel/drivers/virtio/virtio_input.ko:
kernel/drivers/input/evdev.ko:
kernel/drivers/i2c/i2c-core.ko:
kernel/drivers/gpu/drm/drm_panel_orientation_quirks.ko:
kernel/drivers/video/backlight/backlight.ko:
kernel/drivers/gpu/drm/drm.ko: kernel/drivers/i2c/i2c-core.ko kernel/drivers/gpu/drm/drm_panel_orientation_quirks.ko kernel/drivers/video/backlight/backlight.ko
kernel/drivers/gpu/drm/drm_shmem_helper.ko: kernel/drivers/gpu/drm/drm.ko kernel/drivers/i2c/i2c-core.ko kernel/drivers/gpu/drm/drm_panel_orientation_quirks.ko kernel/drivers/video/backlight/backlight.ko
kernel/drivers/video/fbdev/core/syscopyarea.ko:
kernel/drivers/video/fbdev/core/sysfillrect.ko:
kernel/drivers/video/fbdev/core/sysimgblt.ko:
kernel/drivers/video/fbdev/core/fb_sys_fops.ko:
kernel/drivers/video/fbdev/core/fb_io_fops.ko:
kernel/drivers/video/fbdev/core/fb.ko: kernel/drivers/video/fbdev/core/fb_io_fops.ko
kernel/drivers/gpu/drm/drm_kms_helper.ko: kernel/drivers/video/fbdev/core/syscopyarea.ko kernel/drivers/video/fbdev/core/sysfillrect.ko kernel/drivers/video/fbdev/core/sysimgblt.ko kernel/drivers/video/fbdev/core/fb_sys_fops.ko kernel/drivers/video/fbdev/core/fb.ko kernel/drivers/video/fbdev/core/fb_io_fops.ko kernel/drivers/gpu/drm/drm.ko kernel/drivers/i2c/i2c-core.ko kernel/drivers/gpu/drm/drm_panel_orientation_quirks.ko kernel/drivers/video/backlight/backlight.ko
kernel/drivers/gpu/drm/tiny/simpledrm.ko: kernel/drivers/gpu/drm/drm_shmem_helper.ko kernel/drivers/gpu/drm/drm_kms_helper.ko kernel/drivers/video/fbdev/core/syscopyarea.ko kernel/drivers/video/fbdev/core/sysfillrect.ko kernel/drivers/video/fbdev/core/sysimgblt.ko kernel/drivers/video/fbdev/core/fb_sys_fops.ko kernel/drivers/video/fbdev/core/fb.ko kernel/drivers/video/fbdev/core/fb_io_fops.ko kernel/drivers/gpu/drm/drm.ko kernel/drivers/i2c/i2c-core.ko kernel/drivers/gpu/drm/drm_panel_orientation_quirks.ko kernel/drivers/video/backlight/backlight.ko
"""

INIT_SCRIPT = """#!/bin/sh
mount -t proc none /proc
mount -t sysfs none /sys
mount -t devtmpfs none /dev
MOD=/lib/modules/6.6.142-0-virt
""" + "".join(
    f"insmod $MOD/{m} || echo INSMOD_FAILED:{m}\n" for m in INSMOD_ORDER
) + """echo GOMA_OS_MODULES_LOADED
echo GOMA_OS_INIT_REACHED
exec /bin/sh < /dev/console > /dev/console 2>&1
"""


def parse_newc(data: bytes):
    entries = []
    pos = 0
    while pos < len(data):
        hdr = data[pos:pos + 110]
        if len(hdr) < 110 or hdr[:6] != b"070701":
            break
        f = [int(hdr[i:i + 8], 16) for i in range(6, 110, 8)]
        (ino, mode, uid, gid, nlink, mtime, filesize, devmaj, devmin,
         rdevmaj, rdevmin, namesize, check) = f
        name = data[pos + 110:pos + 110 + namesize - 1].decode()
        fpos = (pos + 110 + namesize + 3) & ~3
        body = data[fpos:fpos + filesize]
        entries.append([name, mode, uid, gid, body])
        pos = (fpos + filesize + 3) & ~3
        if name == "TRAILER!!!":
            break
    return entries


def emit_newc(entries) -> bytes:
    out = bytearray()
    ino = 1
    for name, mode, uid, gid, body in entries:
        nameb = name.encode() + b"\0"
        fields = [ino, mode, uid, gid, 1, 0, len(body), 0, 0, 0, 0,
                  len(nameb), 0]
        ino += 1
        hdr = b"070701" + b"".join(b"%08x" % v for v in fields)
        out += hdr + nameb
        while len(out) % 4:
            out.append(0)
        out += body
        while len(out) % 4:
            out.append(0)
    # trailer
    nameb = b"TRAILER!!!\0"
    fields = [ino, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(nameb), 0]
    out += b"070701" + b"".join(b"%08x" % v for v in fields) + nameb
    while len(out) % 4:
        out.append(0)
    return bytes(out)


def main():
    stage, out_path = sys.argv[1], sys.argv[2]
    base_path = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                             "initramfs.cpio.gz")
    entries = parse_newc(gzip.open(base_path, "rb").read())

    # /init を差し替え
    for e in entries:
        if e[0] == "init":
            e[4] = INIT_SCRIPT.encode()

    # モジュール用ディレクトリを追加
    dirs = set()
    for m in INSMOD_ORDER:
        parts = (MODROOT + "/" + m).split("/")[:-1]
        for i in range(1, len(parts) + 1):
            dirs.add("/".join(parts[:i]))
    for d in sorted(dirs):
        if not any(e[0] == d for e in entries):
            entries.append([d, 0o040755, 0, 0, b""])

    # モジュール本体を追加
    for m in INSMOD_ORDER:
        src = os.path.join(stage, MODROOT, m)
        with open(src, "rb") as fh:
            entries.append([MODROOT + "/" + m, 0o100644, 0, 0, fh.read()])
    entries.append([MODROOT + "/modules.dep", 0o100644, 0, 0,
                    MODULES_DEP.encode()])

    raw = emit_newc(entries)
    with open(out_path, "wb") as fh:
        fh.write(gzip.compress(raw, compresslevel=6, mtime=0))
    print(f"wrote {out_path}: {len(raw)} bytes raw, "
          f"{os.path.getsize(out_path)} bytes gz, {len(entries)} entries")


if __name__ == "__main__":
    main()
