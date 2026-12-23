"""python -I scripts/unpack-vigembus.test.py [the official installer]"""

import contextlib
import hashlib
import importlib.util
import io
import json
import pathlib
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
HERE = pathlib.Path(__file__).parent
spec = importlib.util.spec_from_file_location("unpack_vigembus", HERE / "unpack-vigembus.py")
u = importlib.util.module_from_spec(spec)
spec.loader.exec_module(u)
PINS = json.loads((HERE / "vigembus.json").read_text("utf-8"))
COMMITTED = HERE.parent / "drivers" / "vigembus"
REAL = sys.argv.pop(1) if len(sys.argv) > 1 else None


class Test(unittest.TestCase):
    def test_an_archive_is_cut_out(self):
        archive = u.ARCHIVE_MAGIC + bytes(range(256)) * 4
        hidden = bytes(b ^ 0xFF for b in archive[:512]) + archive[512:]
        self.assertEqual(u.cut_archive(b"xyz" + hidden + b"tail", 3, len(archive)), archive)
        for data, at in ((hidden, 1), (hidden[:-1], 0), (b"", 0)):
            with self.assertRaises(ValueError):
                u.cut_archive(data, at, len(archive))

    def test_a_changed_file_is_refused(self):
        want = hashlib.sha256(b"a").hexdigest()
        self.assertEqual(u.checked("a", b"a", want), b"a")
        with self.assertRaises(ValueError):
            u.checked("a", b"b", want)

    def test_the_committed_files_are_the_pinned_ones(self):
        for arch in ("x64", "arm64"):
            folder = COMMITTED / arch
            self.assertEqual({f.name for f in folder.iterdir()}, set(PINS[arch]["files"]))
            for name, want in PINS[arch]["files"].items():
                u.checked(name, (folder / name).read_bytes(), want)

    @unittest.skipUnless(REAL, "no installer given")
    def test_the_official_installer_gives_the_committed_files(self):
        with tempfile.TemporaryDirectory() as d:
            with contextlib.redirect_stdout(io.StringIO()):
                u.main(REAL, d)
            for arch in ("x64", "arm64"):
                for name in PINS[arch]["files"]:
                    got = pathlib.Path(d, arch, name).read_bytes()
                    self.assertEqual(got, (COMMITTED / arch / name).read_bytes())


if __name__ == "__main__":
    unittest.main()
