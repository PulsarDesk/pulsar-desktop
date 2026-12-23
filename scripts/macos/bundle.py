#!/usr/bin/env python3
"""bundle.py <binary> <version> <arch: aarch64|x64> <out dir>

Makes the macOS release files on Linux, where Tauri itself bundles nothing for macOS:
  Pulsar_<arch>.app.tar.gz    the updater's bundle (sign it with `tauri signer sign`)
  Pulsar_<version>_<arch>.dmg the installer: the app and a link to /Applications
Same content as Tauri's own bundle. The app is not signed as a bundle, as before: the linker
signs the Apple silicon binaries ad hoc.

Needs mkfs.hfsplus (hfsprogs), and `hfsplus` + `dmg` of mozilla/libdmg-hfsplus, all on PATH.
"""
import json
import plistlib
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TAURI = ROOT / "src-tauri"


def run(*args):
    done = subprocess.run([str(a) for a in args], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if done.returncode:
        sys.exit(f"{args[0]} failed ({done.returncode}):\n{done.stdout}")
    return done.stdout


def make_app(app, binary, version):
    conf = json.loads((TAURI / "tauri.conf.json").read_text())
    mac = json.loads((TAURI / "tauri.macos.conf.json").read_text())
    contents = app / "Contents"
    resources = contents / "Resources"
    (contents / "MacOS").mkdir(parents=True)
    exe = contents / "MacOS" / "pulsar"
    shutil.copyfile(binary, exe)
    exe.chmod(0o755)
    for name in mac["bundle"]["resources"]:
        dest = resources / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(TAURI / name, dest)
        dest.chmod(0o755)
    shutil.copyfile(TAURI / "icons" / "icon.icns", resources / "icon.icns")
    name = conf["productName"]
    plist = {
        "CFBundleDevelopmentRegion": "English",
        "CFBundleDisplayName": name,
        "CFBundleExecutable": "pulsar",
        "CFBundleIconFile": "icon.icns",
        "CFBundleIdentifier": conf["identifier"],
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": name,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "CSResourcesFileMapped": True,
        "LSMinimumSystemVersion": "10.13",
        "LSRequiresCarbon": True,
        "NSHighResolutionCapable": True,
    }
    plist.update(plistlib.loads((TAURI / "Info.plist").read_bytes()))
    (contents / "Info.plist").write_bytes(plistlib.dumps(plist, sort_keys=False))


def make_tar(app, out):
    def owner(info):
        info.uid, info.gid, info.uname, info.gname = 501, 20, "", ""
        info.mode = 0o755 if info.isdir() or info.mode & 0o100 else 0o644
        return info

    # The ustar format: what the updater's unpacker has read so far.
    with tarfile.open(out, "w:gz", format=tarfile.USTAR_FORMAT) as tar:
        tar.add(app, app.name, filter=owner)


def make_dmg(app, out, work):
    size = sum(f.stat().st_size for f in app.rglob("*") if f.is_file())
    raw = work / "raw.img"
    with open(raw, "wb") as f:
        f.truncate((size // 1_000_000 * 11 // 10 + 12) * 1_000_000 // 4096 * 4096)
    run("mkfs.hfsplus", "-v", app.stem, raw)
    stage = work / "stage"
    stage.mkdir()
    shutil.copytree(app, stage / app.name)
    run("hfsplus", raw, "addall", stage)
    run("hfsplus", raw, "symlink", "/Applications", "/Applications")
    for f in [app, *app.rglob("*")]:
        mode = "755" if f.is_dir() or f.stat().st_mode & 0o100 else "644"
        run("hfsplus", raw, "chmod", mode, f"/{f.relative_to(app.parent).as_posix()}")
    run("dmg", "build", raw, out)


def main():
    if len(sys.argv) != 5 or sys.argv[3] not in ("aarch64", "x64"):
        sys.exit(__doc__.splitlines()[0])
    binary, version, arch, out = sys.argv[1:]
    out = Path(out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        app = Path(tmp) / "app" / "Pulsar.app"
        make_app(app, binary, version)
        make_tar(app, out / f"Pulsar_{arch}.app.tar.gz")
        make_dmg(app, out / f"Pulsar_{version}_{arch}.dmg", Path(tmp))
    for f in sorted(out.iterdir()):
        print(f"{f.stat().st_size:>10} {f.name}")


if __name__ == "__main__":
    main()
