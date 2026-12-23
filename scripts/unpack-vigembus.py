#!/usr/bin/env python3
"""Take the signed ViGEmBus driver files out of its official installer.

    python -I scripts/unpack-vigembus.py <ViGEmBus_….exe> <destination folder>

This is how `drivers/vigembus/{x64,arm64}` was made, and how anybody can check it: upstream is
archived (no new release will come), so the files are committed and a build downloads nothing.
The installer is never run. Everything is pinned in vigembus.json: the installer's sha256, the
place of the 7-Zip archive in it, and each file's sha256. A file that differs by one bit is not
written, so Microsoft's signature on the package stays valid.

Windows only: its own tar.exe (Windows 10 1803 or newer) reads the archive.
"""

import hashlib
import json
import os
import pathlib
import subprocess
import sys
import tempfile

ARCHIVE_MAGIC = b"7z\xbc\xaf\x27\x1c"
# Where the archive keeps each architecture.
FOLDERS = {"x64": "", "arm64": "ARM64/"}


def cut_archive(installer: bytes, offset: int, size: int) -> bytes:
    """An Advanced Installer setup holds its archives behind the program, with the first 512
    bytes inverted."""
    part = installer[offset : offset + size]
    part = bytes(b ^ 0xFF for b in part[:512]) + part[512:]
    if len(part) != size or not part.startswith(ARCHIVE_MAGIC):
        raise ValueError(f"no archive at {offset}")
    return part


def checked(name: str, data: bytes, want: str) -> bytes:
    got = hashlib.sha256(data).hexdigest()
    if got != want:
        raise ValueError(f"{name}: sha256 {got}, expected {want}")
    return data


def read(archive: str, name: str) -> bytes:
    tar = pathlib.Path(os.environ.get("SystemRoot", r"C:\Windows"), "System32", "tar.exe")
    r = subprocess.run([str(tar), "-xOf", archive, name], capture_output=True)
    if r.returncode:
        raise ValueError(f"{name}: {r.stderr.decode(errors='replace').strip()}")
    return r.stdout


def main(installer: str, dest: str) -> None:
    pins = json.loads(pathlib.Path(__file__).with_name("vigembus.json").read_text("utf-8"))
    data = checked("installer", pathlib.Path(installer).read_bytes(), pins["sha256"])
    files = {}
    with tempfile.TemporaryDirectory() as tmp:
        archive = pathlib.Path(tmp, "files.7z")
        archive.write_bytes(cut_archive(data, **pins["archive"]))
        for arch, folder in FOLDERS.items():
            for name, want in pins[arch]["files"].items():
                files[f"{arch}/{name}"] = checked(name, read(str(archive), folder + name), want)
    for name, part in files.items():
        out = pathlib.Path(dest, name)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(part)
        print(f"  -> {out} ({len(part)} bytes, sha256 ok)")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    try:
        main(*sys.argv[1:])
    except (OSError, ValueError) as e:
        sys.exit(f"unpack-vigembus: {e}")
