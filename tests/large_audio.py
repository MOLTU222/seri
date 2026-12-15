"""Opt-in RF64 test. Needs SERI_BIN and 14 GiB free. Windows records peak working set."""
import hashlib
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import time

BIN = os.environ["SERI_BIN"]
N = (1 << 31) + 173
SIZE = 80 + N * 2


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def run(cwd, *args):
    start = time.monotonic()
    p = subprocess.Popen([BIN, *args], cwd=cwd, stdout=subprocess.DEVNULL)
    temporary = peak = 0
    if os.name == "nt":
        import ctypes as c
        class Counters(c.Structure):
            _fields_ = [("cb", c.c_ulong), ("faults", c.c_ulong), ("peak", c.c_size_t),
                        ("rest", c.c_size_t * 7)]
        info = Counters()
        info.cb = c.sizeof(info)
    while p.poll() is None:
        if os.name == "nt" and c.windll.psapi.GetProcessMemoryInfo(
                c.c_void_p(int(p._handle)), c.byref(info), info.cb):
            peak = max(peak, info.peak)
        try:
            temporary = max(temporary, sum(f.stat().st_size for f in root.rglob("*.tmp") if f.is_file()))
        except FileNotFoundError:
            pass
        time.sleep(0.025)
    assert p.returncode == 0, args
    print(*args, round(time.monotonic() - start, 2), "peak", peak, "temp", temporary, flush=True)


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    src = root / "work"
    src.mkdir()
    path = src / "large.wav"
    run(src, "init")
    run(src, "config", "user.name", "Test")
    run(src, "config", "user.email", "test@example.com")
    with path.open("wb") as f:
        f.write(b"RF64" + b"\xff" * 4 + b"WAVEds64")
        f.write(struct.pack("<IQQQI", 28, SIZE-8, 2*N, N, 0))
        f.write(b"fmt " + struct.pack("<IHHIIHH", 16, 1, 1, 48000, 96000, 2, 16))
        f.write(b"data" + b"\xff" * 4)
        for i in (0, 2**30, 2**31-1, 2**31, N-1):
            f.seek(80+2*i)
            f.write(struct.pack("<H", (i+1) % 65535 + 1))
    expected = digest(path)
    print("input", path.stat().st_size, N, expected, flush=True)
    run(src, "add", path.name)
    run(src, "commit", "-m", "large")
    run(src, "diff", "HEAD")
    run(src, "show", "HEAD:large.wav", "-o", str(root/"copy.wav"))
    assert digest(root/"copy.wav") == expected
    path.unlink()
    run(src, "restore", path.name)
    assert digest(path) == expected
    run(src, "fsck")
    run(src, "gc", "--prune-now")
    clone = root / "clone"
    run(root, "clone", str(src), str(clone))
    assert digest(clone/path.name) == expected
    (clone/path.name).unlink()
    run(clone, "restore", path.name)
    assert digest(clone/path.name) == expected
    print("4/4 SHA-256 OK")
