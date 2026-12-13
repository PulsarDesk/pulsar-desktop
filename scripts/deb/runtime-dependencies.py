#!/usr/bin/env python3
"""Generate Tauri DEB dependencies from the actual release executables.

Run on the distribution that built the binaries, before bundling.
This does not install packages or edit the platform config.
"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile

# GStreamer loads these elements at runtime; dpkg-shlibdeps cannot see dlopen
# dependencies. They are required for the existing Wayland/x264 fallback.
GST_RUNTIME = (
    "gstreamer1.0-tools",
    "gstreamer1.0-pipewire",
    "gstreamer1.0-plugins-base",
    "gstreamer1.0-plugins-good",
    "gstreamer1.0-plugins-bad",
    "gstreamer1.0-plugins-ugly",
)


def generate(binaries):
    args = []
    for path in binaries:
        path = path.resolve(strict=True)
        dynamic = subprocess.check_output(["readelf", "-d", str(path)], text=True)
        if "(NEEDED)" in dynamic:
            args += ["-e" + str(path)]
    if not args:
        raise RuntimeError("no dynamically linked executables supplied")
    with tempfile.TemporaryDirectory(prefix="pulsar-shlibdeps-") as directory:
        control = Path(directory) / "debian/control"
        control.parent.mkdir()
        control.write_text(
            "Source: pulsar\nSection: net\nPriority: optional\n"
            "Maintainer: PulsarDesk\n\nPackage: pulsar\n"
            "Architecture: any\nDescription: Local shared library dependency analysis\n"
        )
        output = subprocess.check_output(
            ["dpkg-shlibdeps", "-O", *args], cwd=directory, text=True
        )
    lines = [line for line in output.splitlines() if line.startswith("shlibs:Depends=")]
    if len(lines) != 1:
        raise RuntimeError(f"unexpected dpkg-shlibdeps result: {output!r}")
    dependencies = [entry.strip() for entry in lines[0].split("=", 1)[1].split(",")]
    if not all(dependencies):
        raise RuntimeError("empty shared library dependency")
    return list(dict.fromkeys([*dependencies, *GST_RUNTIME]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("binaries", nargs="+", type=Path)
    args = parser.parse_args()
    dependencies = generate(args.binaries)
    overlay = {"bundle": {"linux": {"deb": {"depends": dependencies}}}}
    args.output.write_text(json.dumps(overlay, indent=2) + "\n")
    print(json.dumps(overlay, indent=2))


if __name__ == "__main__":
    main()
