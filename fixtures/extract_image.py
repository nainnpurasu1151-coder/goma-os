#!/usr/bin/env python3
"""Alpine の vmlinuz-virt（zimg 形式）から ARM64 カーネル Image を取り出す。

zimg は先頭に小さなスタブがあり、その後ろに gzip 圧縮された Image が続く。
gzip マジックを検索し、最初のストリームだけを展開する。
検証済み: Alpine linux-virt 6.6.134 / 6.6.142 の vmlinuz-virt から
展開した結果が、起動実績のある Image とバイト単位で一致すること。

使い方: python3 extract_image.py <vmlinuz-virt> <出力 Image>
"""

import hashlib
import sys
import zlib

# 起動実績のある Image-6.6.142-virt の SHA-256（公開配布物の検証用）
EXPECTED_SHA256 = {
    34406400: "4f5b3afb7439ea96f5c1950b35dee7c919ccc92dadee9df8acb41c9ef48a135e",
}


def main():
    src, out_path = sys.argv[1], sys.argv[2]
    data = open(src, "rb").read()
    if data[4:8] != b"zimg":
        raise SystemExit("zimg magic not found; unexpected vmlinuz format")
    off = data.find(b"\x1f\x8b\x08")
    if off < 0:
        raise SystemExit("gzip stream not found in vmlinuz")
    d = zlib.decompressobj(31)
    out = d.decompress(data[off:]) + d.flush()
    if len(out) < 10_000_000 or out[0x38:0x3C] != b"ARMd":
        raise SystemExit("extracted data does not look like an ARM64 Image")
    digest = hashlib.sha256(out).hexdigest()
    expected = EXPECTED_SHA256.get(len(out))
    if expected is not None and digest != expected:
        raise SystemExit(f"Image sha256 mismatch: {digest} != {expected}")
    with open(out_path, "wb") as fh:
        fh.write(out)
    print(f"wrote {out_path}: {len(out)} bytes, sha256 {digest}")


if __name__ == "__main__":
    main()
