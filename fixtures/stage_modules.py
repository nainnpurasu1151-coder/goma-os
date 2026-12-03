#!/usr/bin/env python3
"""linux-virt パッケージ展開ツリーから、P3 initramfs 用モジュールを
ステージングDirへ配置する（.ko.gz を展開し、lib/modules/<rel>/ の形にする）。

モジュール一覧は make_initramfs_p3.py の INSMOD_ORDER が正。

使い方: python3 stage_modules.py <apk展開Dir> <ステージングDir>
"""

import gzip
import importlib.util
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location(
    "make_initramfs_p3", os.path.join(HERE, "make_initramfs_p3.py"))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


def main():
    apk_dir, stage = sys.argv[1], sys.argv[2]
    for rel_path in mod.INSMOD_ORDER:
        src = os.path.join(apk_dir, mod.MODROOT, rel_path + ".gz")
        dst = os.path.join(stage, mod.MODROOT, rel_path)
        with gzip.open(src, "rb") as fh:
            body = fh.read()
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        with open(dst, "wb") as fh:
            fh.write(body)
        print(f"staged {rel_path}: {len(body)} bytes")


if __name__ == "__main__":
    main()
