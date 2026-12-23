#!/usr/bin/env python3
"""Pack the app folder that pulsar-setup carries inside itself.

    python -I scripts/pack-setup.py <x64|arm64> <folder> <output file>

The layout, read by crates/pulsar-setup/src/payload.rs:

    8 bytes   "PULSARP1"
    32 bytes  sha256 of everything after it
    4 bytes   length of the list (little endian)
    ...       the list: JSON, [{"path", "size", "sha256"}, ...]
    ...       one xz stream with the files back to back, in the order of the list

One stream for all files packs a third smaller than a zip. The 16 MB dictionary is what
unpacking needs as memory. Standard library only.
"""

import hashlib
import json
import lzma
import pathlib
import sys

MAGIC = b"PULSARP1"
DICT = 16 << 20
# Measured on the real files. x64: a filter for call targets saves 0.7 MB (its ARM64 sibling
# makes the package bigger). arm64: instructions are 4 bytes each, which lp=2 tells the packer.
LZMA2 = {"id": lzma.FILTER_LZMA2, "preset": 9 | lzma.PRESET_EXTREME, "dict_size": DICT}
FILTERS = {
    "x64": [{"id": lzma.FILTER_X86}, LZMA2],
    "arm64": [{**LZMA2, "lc": 2, "lp": 2, "pb": 2}],
}


def pack(arch: str, folder: pathlib.Path) -> bytes:
    names = sorted(p.relative_to(folder).as_posix() for p in folder.rglob("*") if p.is_file())
    if "pulsar.exe" not in names:
        raise ValueError(f"no pulsar.exe in {folder}")
    index, data = [], bytearray()
    for name in names:
        d = (folder / name).read_bytes()
        index.append({"path": name, "size": len(d), "sha256": hashlib.sha256(d).hexdigest()})
        data += d
    listing = json.dumps(index, separators=(",", ":")).encode()
    xz = lzma.compress(data, lzma.FORMAT_XZ, check=lzma.CHECK_CRC32, filters=FILTERS[arch])
    rest = len(listing).to_bytes(4, "little") + listing + xz
    return MAGIC + hashlib.sha256(rest).digest() + rest


def main(arch: str, folder: str, output: str) -> None:
    src = pathlib.Path(folder)
    raw = sum(p.stat().st_size for p in src.rglob("*") if p.is_file())
    packed = pack(arch, src)
    pathlib.Path(output).write_bytes(packed)
    print(f"{output}: {raw} -> {len(packed)} bytes")


if __name__ == "__main__":
    if len(sys.argv) != 4 or sys.argv[1] not in FILTERS:
        sys.exit(__doc__)
    try:
        main(*sys.argv[1:])
    except (OSError, ValueError) as e:
        sys.exit(f"pack-setup: {e}")
