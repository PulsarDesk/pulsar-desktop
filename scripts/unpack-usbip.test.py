"""python -I scripts/unpack-usbip.test.py [folder with the two official installers]"""

import hashlib
import importlib.util
import json
import lzma
import pathlib
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
HERE = pathlib.Path(__file__).parent
spec = importlib.util.spec_from_file_location("unpack_usbip", HERE / "unpack-usbip.py")
u = importlib.util.module_from_spec(spec)
spec.loader.exec_module(u)
PINS = json.loads((HERE / "usbip-win2.json").read_text("utf-8"))
REAL = pathlib.Path(sys.argv.pop(1)) if len(sys.argv) > 1 else None


def block(data: bytes) -> bytes:
    c = lzma.compress(
        data, format=lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_LZMA2, "dict_size": 1 << 16}]
    )
    return b"zlb\x1a" + bytes([8]) + c


def pins(files: dict, call=False) -> dict:
    return {
        "callTransform": call,
        "sizes": {n: len(d) for n, d in files.items()},
        "files": {n: hashlib.sha256(d).hexdigest() for n, d in files.items()},
    }


class Test(unittest.TestCase):
    def test_a_block_is_found_and_unpacked(self):
        data = bytes(range(256)) * 50
        self.assertEqual(u.unpack_block(b"xyz" + block(data) + b"tail", 3), data)
        for bad in (b"", b"xyz" + block(data)):
            with self.assertRaises(ValueError):
                u.unpack_block(bad, 0)
        with self.assertRaises((ValueError, lzma.LZMAError)):
            u.unpack_block(block(data)[:-20], 0)

    def test_call_targets_become_relative_again(self):
        # CALL at 0x10 to 0x40: relative 0x2B, stored as absolute 0x40. A backward JMP at 0x20
        # to 0x05: relative -0x20.
        code = bytearray(0x60)
        code[0x10:0x15] = b"\xe8\x40\x00\x00\x00"
        code[0x20:0x25] = b"\xe9\x05\x00\x00\x00"
        got = u.undo_call_transform(bytes(code))
        self.assertEqual(got[0x10:0x15], b"\xe8" + (0x40 - 0x15).to_bytes(4, "little"))
        self.assertEqual(got[0x20:0x25], b"\xe9" + (5 - 0x25).to_bytes(4, "little", signed=True))
        # Not an address (high byte neither 0 nor FF): untouched.
        plain = b"\xe8\x01\x02\x03\x04" + bytes(20)
        self.assertEqual(u.undo_call_transform(plain), plain)

    def test_a_changed_file_is_refused(self):
        files = {"a.inf": b"one", "b.cat": b"three"}
        self.assertEqual(u.split(b"onethree", pins(files)), files)
        for bad in (b"onethreE", b"onethreee", b"onethre"):
            with self.assertRaises(ValueError):
                u.split(bad, pins(files))

    def test_another_installer_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            exe = pathlib.Path(d) / "x.exe"
            exe.write_bytes(b"MZ")
            with self.assertRaises(ValueError):
                u.main("x64", str(exe), d + "/out")
            self.assertFalse((pathlib.Path(d) / "out").exists())

    def test_the_pins_are_complete(self):
        for arch in ("x64", "arm64"):
            p = PINS[arch]
            self.assertIn(PINS["version"], p["installer"])
            self.assertTrue(p["installer"].endswith(f"-{arch}.exe"))
            self.assertEqual(list(p["sizes"]), list(p["files"]))
            self.assertEqual(len(p["files"]), 6)

    @unittest.skipUnless(REAL, "no folder with the installers given")
    def test_the_real_installers(self):
        for arch in ("x64", "arm64"):
            with tempfile.TemporaryDirectory() as d:
                u.main(arch, str(REAL / PINS[arch]["installer"].rsplit("/", 1)[1]), d)
                self.assertEqual(sorted(p.name for p in pathlib.Path(d).iterdir()), sorted(PINS[arch]["files"]))


if __name__ == "__main__":
    unittest.main()
