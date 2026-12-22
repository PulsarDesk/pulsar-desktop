#!/usr/bin/env python3
"""Generate the Tauri .deb / .rpm dependencies from the actual release executables.

Run on the distribution that built the binaries, before bundling.
This does not install packages or edit the platform config.

With --libav <dir> (scripts/gst/build-gst-libav.sh's output) both packages also carry our small
libgstpulsarlibav.so (H.264 + HEVC software decoding) and its licence. It goes to a private folder,
/usr/lib/Pulsar/resources/gst-plugins, never into the system's plugin folder.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile

# GStreamer loads these elements at runtime; dpkg-shlibdeps cannot see dlopen
# dependencies. They are required for hosting (Wayland and X11 capture, x264) and for the
# renderer's decoding. libmpv is loaded at runtime too, but it is only an optional fallback:
# tauri.linux.conf.json recommends it. Decoders: plugins-bad has H.264 (openh264), HEVC
# (libde265, 8-bit 4:2:0 only) and AV1 (aom); tauri.linux.conf.json recommends
# gstreamer1.0-libav for faster H.264 / HEVC, 10-bit and 4:4:4.
GST_RUNTIME = (
    "gstreamer1.0-tools",
    "gstreamer1.0-pipewire",
    "gstreamer1.0-plugins-base",
    "gstreamer1.0-plugins-good",
    "gstreamer1.0-plugins-bad",
    "gstreamer1.0-plugins-ugly",
)

# The same for the .rpm, which has one file for Fedora and openSUSE. Their package names differ
# (gstreamer1-plugins-good / gstreamer-plugins-good), but both distributions' packages provide
# one name per GStreamer element. Checked in the repositories of Fedora 43, openSUSE Tumbleweed
# and Leap 16.0 (2026-12-22). One element stands for its whole package:
RPM_GST_RUNTIME = (
    "/usr/bin/gst-launch-1.0",
    "/usr/bin/gst-inspect-1.0",
    "gstreamer1(element-appsink)()(64bit)",  # plugins-base
    "gstreamer1(element-ximagesrc)()(64bit)",  # plugins-good
    "gstreamer1(element-h264parse)()(64bit)",  # plugins-bad: parsers, VA-API, aom (AV1)
    "gstreamer1(element-pipewiresrc)()(64bit)",  # pipewire-gstreamer / gstreamer-plugin-pipewire
)
# No distribution repository has x264enc or an HEVC decoder (RPM Fusion / Packman do), so
# those can only be recommended: tauri.linux.conf.json.

PLUGIN_DIR = "/usr/lib/Pulsar/resources/gst-plugins"
LICENSE_DIR = "/usr/share/doc/pulsar/gst-libav"


def needed(path):
    """The sonames an executable links."""
    dynamic = subprocess.check_output(["readelf", "-d", str(path)], text=True)
    return re.findall(r"\(NEEDED\).*\[(.+)\]", dynamic)


def rpm_generate(binaries):
    """RPM names a library dependency after its soname, the same on every distribution."""
    sonames = {n for path in binaries for n in needed(path) if not n.startswith("ld-linux")}
    return [f"{n}()(64bit)" for n in sorted(sonames)] + list(RPM_GST_RUNTIME)


def generate(binaries, gst=True):
    args = []
    for path in binaries:
        path = path.resolve(strict=True)
        if needed(path):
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
    return list(dict.fromkeys([*dependencies, *(GST_RUNTIME if gst else ())]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--shlibs-only", action="store_true",
                        help="only the linked libraries, without the GStreamer plugin packages")
    parser.add_argument("--print-gst", action="store_true",
                        help="print the GStreamer packages the .deb requires and exit (CI smoke)")
    parser.add_argument("--libav", type=Path,
                        help="output folder of scripts/gst/build-gst-libav.sh to put in the packages")
    parser.add_argument("binaries", nargs="*", type=Path)
    args = parser.parse_args()
    if args.print_gst:
        print(*GST_RUNTIME)
        return
    if not args.output or not args.binaries:
        parser.error("--output and at least one binary are required")
    files = {}
    binaries = list(args.binaries)
    if args.libav:
        plugin = (args.libav / "libgstpulsarlibav.so").resolve(strict=True)
        licenses = (args.libav / "libav-licenses").resolve(strict=True)
        binaries.append(plugin)
        files = {f"{PLUGIN_DIR}/{plugin.name}": str(plugin)}
        files.update({f"{LICENSE_DIR}/{f.name}": str(f) for f in sorted(licenses.iterdir())})
    deb = {"depends": generate(binaries, gst=not args.shlibs_only)}
    linux = {"deb": deb}
    if not args.shlibs_only:
        linux["rpm"] = {"depends": rpm_generate(binaries)}
    if files:
        for package in linux.values():
            package["files"] = files
    overlay = {"bundle": {"linux": linux}}
    args.output.write_text(json.dumps(overlay, indent=2) + "\n")
    print(json.dumps(overlay, indent=2))


if __name__ == "__main__":
    main()
