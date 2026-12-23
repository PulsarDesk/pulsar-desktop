"""python -I scripts/pack-setup.test.py [x64|arm64 <app folder>]"""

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
spec = importlib.util.spec_from_file_location("pack_setup", HERE / "pack-setup.py")
p = importlib.util.module_from_spec(spec)
spec.loader.exec_module(p)
REAL = sys.argv[1:3] if len(sys.argv) > 2 else None
del sys.argv[1:]


def unpack(data: bytes) -> dict:
    assert data[:8] == p.MAGIC and hashlib.sha256(data[40:]).digest() == data[8:40]
    n = int.from_bytes(data[40:44], "little")
    raw, at, files = lzma.decompress(data[44 + n :]), 0, {}
    for f in json.loads(data[44 : 44 + n]):
        files[f["path"]] = raw[at : at + f["size"]]
        at += f["size"]
        assert hashlib.sha256(files[f["path"]]).hexdigest() == f["sha256"]
    assert at == len(raw)
    return files


class Test(unittest.TestCase):
    def test_both_architectures_come_back(self):
        files = {"pulsar.exe": b"\xe8\1\2\0\0" * 5000, "resources/a b/x.dll": b"", "resources/y": b"1"}
        with tempfile.TemporaryDirectory() as d:
            for name, data in files.items():
                (pathlib.Path(d) / name).parent.mkdir(parents=True, exist_ok=True)
                (pathlib.Path(d) / name).write_bytes(data)
            for arch in ("x64", "arm64"):
                self.assertEqual(unpack(p.pack(arch, pathlib.Path(d))), files)

    def test_a_folder_without_the_app_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            (pathlib.Path(d) / "x").write_bytes(b"x")
            with self.assertRaises(ValueError):
                p.pack("x64", pathlib.Path(d))

    @unittest.skipUnless(REAL, "no app folder given")
    def test_a_real_app_folder(self):
        folder = pathlib.Path(REAL[1])
        want = {f.relative_to(folder).as_posix(): f.read_bytes() for f in folder.rglob("*") if f.is_file()}
        self.assertEqual(unpack(p.pack(REAL[0], folder)), want)


if __name__ == "__main__":
    unittest.main()
