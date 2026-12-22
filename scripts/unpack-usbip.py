#!/usr/bin/env python3
"""Take the signed usbip-win2 driver files out of its official installer.

    python -I scripts/unpack-usbip.py <x64|arm64> <USBip-….exe> <destination folder>

Pulsar ships the two driver packages only, not the 19 to 26 MB installer. The installer is
never run: this reads the one compressed block that holds the drivers. Everything is pinned in
usbip-win2.json: the installer's sha256 (GitHub publishes it for the release asset), the
block's position, each file's size, and each file's sha256. A file that differs by one bit is
not written, so Microsoft's signature on the packages stays valid.

A new usbip-win2 version needs new pins (docs/agents/windows-drivers.md says how to get them).
Standard library only.
"""

import hashlib
import json
import lzma
import pathlib
import sys

BLOCK_MAGIC = b"zlb\x1a"


def unpack_block(installer: bytes, offset: int) -> bytes:
    """One block of an Inno Setup installer: a magic, the dictionary size code, raw LZMA2."""
    code = installer[offset + 4] if len(installer) > offset + 4 else 255
    if installer[offset : offset + 4] != BLOCK_MAGIC or code > 40:
        raise ValueError(f"no compressed block at {offset}")
    size = 0xFFFFFFFF if code == 40 else (2 | (code & 1)) << (code // 2 + 11)
    d = lzma.LZMADecompressor(
        format=lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_LZMA2, "dict_size": size}]
    )
    data = d.decompress(installer[offset + 5 :])
    if not d.eof:
        raise ValueError("the compressed block is cut off")
    return data


def undo_call_transform(data: bytes) -> bytes:
    """Inno Setup rewrites the targets of x86/x64 CALL and JMP instructions in program files
    from relative to absolute (they compress better). Turn them back, as its setup does."""
    out = bytearray(data)
    for start in range(0, len(out), 0x10000):
        end = min(start + 0x10000, len(out)) - 4
        i = start
        while i < end:
            if out[i] not in (0xE8, 0xE9):
                i += 1
                continue
            i += 1
            if out[i + 3] in (0x00, 0xFF):
                here = (i + 4) & 0xFFFFFF
                rel = (int.from_bytes(out[i : i + 3], "little") - here) & 0xFFFFFF
                if rel & 0x800000:
                    out[i + 3] ^= 0xFF
                out[i : i + 3] = rel.to_bytes(3, "little")
            i += 4
    return bytes(out)


def split(data: bytes, pins: dict) -> dict:
    """The files of the block, each checked against its pinned hash."""
    if sum(pins["sizes"].values()) != len(data):
        raise ValueError(f"the block has {len(data)} bytes, expected {sum(pins['sizes'].values())}")
    files, at = {}, 0
    for name, size in pins["sizes"].items():
        part = data[at : at + size]
        at += size
        if name.endswith(".sys") and pins["callTransform"]:
            part = undo_call_transform(part)
        got = hashlib.sha256(part).hexdigest()
        if got != pins["files"][name]:
            raise ValueError(f"{name}: sha256 {got}, expected {pins['files'][name]}")
        files[name] = part
    return files


def main(arch: str, installer: str, dest: str) -> None:
    pins = json.loads(pathlib.Path(__file__).with_name("usbip-win2.json").read_text("utf-8"))[arch]
    data = pathlib.Path(installer).read_bytes()
    got = hashlib.sha256(data).hexdigest()
    if got != pins["sha256"]:
        raise ValueError(f"installer sha256 {got}, expected {pins['sha256']}")
    files = split(unpack_block(data, pins["block"]), pins)
    out = pathlib.Path(dest)
    out.mkdir(parents=True, exist_ok=True)
    for name, part in files.items():
        (out / name).write_bytes(part)
        print(f"  -> {out / name} ({len(part)} bytes, sha256 ok)")


if __name__ == "__main__":
    if len(sys.argv) != 4 or sys.argv[1] not in ("x64", "arm64"):
        sys.exit(__doc__)
    try:
        main(*sys.argv[1:])
    except (OSError, ValueError, lzma.LZMAError) as e:
        sys.exit(f"unpack-usbip: {e}")
