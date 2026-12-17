#!/usr/bin/env python3
"""Regenerate the checked-in Windows icon resource from the Clerk PNG.

This offline maintainer script uses Pillow, not Cargo or the app at runtime.
The 256px entry is the untouched PNG; smaller entries are mechanical resamples.
"""

import struct
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
PNG = ROOT / "assets/the-clerk.png"
RES = ROOT / "assets/the-clerk-win.res"


def resource(kind, ident, data):
    # Win32 RESOURCEHEADER with ordinal type/name, neutral language.
    header = struct.pack(
        "<IIHHHHIHHII",
        len(data), 32, 0xFFFF, kind, 0xFFFF, ident, 0,
        0x1030 if kind else 0, 0, 0, 0,
    )
    return header + data + bytes(-len(data) % 4)


def bitmap(image, size):
    rgba = image.resize((size, size), Image.Resampling.LANCZOS)
    bgra = rgba.tobytes("raw", "BGRA")
    xor = bytearray()
    and_mask = bytearray()
    for y in range(size - 1, -1, -1):
        row = bgra[y * 4 * size:(y + 1) * 4 * size]
        xor.extend(row)
        mask_row = bytearray(((size + 31) // 32) * 4)
        for x in range(size):
            if row[4 * x + 3] == 0:
                mask_row[x // 8] |= 0x80 >> (x % 8)
        and_mask.extend(mask_row)
    # 32-bit ICO DIB height includes both the XOR bitmap and the 1-bit AND mask.
    header = struct.pack("<IiiHHIIiiII", 40, size, 2 * size, 1, 32, 0, 0, 0, 0, 0, 0)
    return header + xor + and_mask


def main():
    with Image.open(PNG) as original:
        if original.format != "PNG" or original.size != (256, 256) or original.mode != "RGBA":
            raise ValueError("The Clerk icon should be a 256×256 RGBA PNG")
        images = [(size, bitmap(original, size)) for size in (16, 24, 32, 48, 64)]
    images.append((256, PNG.read_bytes()))
    group = bytearray(struct.pack("<HHH", 0, 1, len(images)))
    result = bytearray(resource(0, 0, b""))
    for ident, (size, data) in enumerate(images, start=1):
        result.extend(resource(3, ident, data))  # RT_ICON
        dimension = size % 256  # 0 represents 256 in a group entry
        group.extend(struct.pack("<BBBBHHIH", dimension, dimension, 0, 0, 1, 32, len(data), ident))
    result.extend(resource(14, 1, group))  # RT_GROUP_ICON
    RES.write_bytes(result)


if __name__ == "__main__":
    main()
