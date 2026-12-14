"""Benchmark Rust varispeed encoding and verify both revisions with Python.

Run `python tests/rs_bench.py` with SERI_BIN pointing to the release build.
The Python packages and ffmpeg requirements match tests/interop.py.
"""
import os
from pathlib import Path
import shutil
import sys
import tempfile
from time import perf_counter

import soundfile as sf

from interop import REFERENCE, command, digest, tempo_song, transform_count


def object_bytes(root):
    return sum(p.stat().st_size for p in (root / ".seri" / "objects").glob("*/*"))


def benchmark(base, rust, python):
    root = base / "max"
    root.mkdir()
    song = root / "song.wav"
    tempo_song(song)
    original = digest(song.name, song.read_bytes())
    command(root, rust, "init")
    command(root, rust, "add", song.name)
    command(root, rust, "commit", "-m", "original")
    initial_size = object_bytes(root)

    changed = base / "varispeed.wav"
    command(root, ["ffmpeg"], "-v", "error", "-i", song.name, "-af",
            "asetrate=46560,aresample=48000", "-c:a", "pcm_s24le", str(changed))
    edited = digest(song.name, changed.read_bytes())
    duration = sf.info(changed).duration

    # Use separate object stores so the fast run cannot pre-empt max by PCM ID.
    fast = shutil.copytree(root, base / "fast")
    for effort, repo in (("fast", fast), ("max", root)):
        shutil.copyfile(changed, repo / song.name)
        started = perf_counter()
        command(repo, rust, "add", "--effort", effort, song.name)
        elapsed = perf_counter() - started
        added = object_bytes(repo) - initial_size
        command(repo, rust, "commit", "-m", "varispeed")
        count = transform_count(repo, "rs")
        print(f"Rust add --effort {effort}: {elapsed:.3f} s for {duration:.3f} s "
              f"({elapsed / duration:.4f}x), +{added} object bytes, "
              f"{count} rs blocks", flush=True)
        if bool(count) != (effort == "max"):
            raise AssertionError(f"unexpected rs count for {effort}: {count}")
        if effort == "max" and elapsed > 3 * duration:
            raise AssertionError("Rust add --effort max exceeded 3x audio duration")

    command(root, python, "fsck")
    history = command(root, python, "log")
    if "original" not in history or "varispeed" not in history:
        raise AssertionError(f"incomplete history\n{history}")
    for source, expected in (("HEAD~1", original), ("HEAD", edited)):
        song.unlink()
        command(root, python, "restore", "--source", source, song.name)
        if digest(song.name, song.read_bytes()) != expected:
            raise AssertionError(f"wrong restored WAV for {source}")
    print("Rust -> Python rs: fsck, log, restore OK (2 WAV SHA-256 checks)")


def main():
    if not os.environ.get("SERI_BIN"):
        raise SystemExit("Set SERI_BIN to the Rust seri executable.")
    rust = [str(Path(os.environ["SERI_BIN"]).resolve(strict=True))]
    with tempfile.TemporaryDirectory(prefix="seri-rs-") as tmp:
        base = Path(tmp)
        for name in ("bin", "seri"):
            shutil.copytree(REFERENCE / name, base / name,
                            ignore=shutil.ignore_patterns("__pycache__", "*.so"))
        benchmark(base, rust, [sys.executable, str(base / "bin" / "seri")])


if __name__ == "__main__":
    main()
