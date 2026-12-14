"""Measure WSOLA encoding, verify source use, and restore both commits with Python.

Set SERI_BIN to a Rust release build. Run without flags for tempo_test.py's
atempo edit, --partial for a change spanning a full block, or --inside
for a change confined to part of a block.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from time import perf_counter

import numpy as np
import soundfile as sf
import zstandard as zstd

from interop import REFERENCE, command, digest, tempo_song
from rs_bench import object_bytes


def atempo(root, song, edited, region):
    if region is None:
        command(root, ["ffmpeg"], "-v", "error", "-i", song.name,
                "-af", "atempo=1.03", "-c:a", "pcm_s24le", str(edited))
        return

    # Local tempo differs from the ratio of the two complete file lengths.
    begin, end = region
    middle = edited.with_name("middle.wav")
    command(root, ["ffmpeg"], "-v", "error", "-i", song.name,
            "-af", f"atrim=start={begin}:end={end},asetpts=PTS-STARTPTS,atempo=1.06",
            "-c:a", "pcm_s24le", str(middle))
    x, rate = sf.read(song, dtype="int32")
    y, new_rate = sf.read(middle, dtype="int32")
    if new_rate != rate or abs(len(y) - (end-begin)*rate/1.06) > 0.1*rate:
        raise AssertionError("unexpected partial edit duration or rate")
    prefix, suffix = x[:begin * rate], x[end * rate:]
    sf.write(edited, np.concatenate([prefix, y, suffix]), rate, subtype="PCM_24")
    result, _ = sf.read(edited, dtype="int32")
    if not (np.array_equal(result[:len(prefix)], prefix)
            and np.array_equal(result[-len(suffix):], suffix)):
        raise AssertionError("partial edit changed samples outside the selected range")


def block_report(root):
    """Return block numbers using ola in a COPY and summarize the stored models."""
    repo = root / ".seri"

    def record(oid):
        raw = (repo / "objects" / oid[:2] / oid[2:]).read_bytes()
        if raw[:4] != b"SRO1":
            raise AssertionError(f"bad record magic: {oid}")
        start = 8 + int.from_bytes(raw[4:8], "little")
        return json.loads(raw[8:start]), raw[start:]

    entries = json.loads((repo / "index").read_bytes())["entries"]
    header, payload = record(entries["song.wav"]["id"])
    if (header["type"], header["enc"]) != ("audio", "raw"):
        raise AssertionError("expected a raw audio descriptor")
    decoder = zstd.ZstdDecompressor()
    audio = json.loads(decoder.decompress(payload, max_output_size=1 << 26))
    ola = set()
    for i, row in enumerate(audio["blocks"], 1):
        oid, = row  # tempo_song is mono
        header, data = record(oid)
        if header["enc"] != "delta":
            print(f"  block {i}: {header['enc']}")
            continue
        if data[:4] != b"SRD1":
            raise AssertionError(f"bad delta magic: {oid}")
        size = int.from_bytes(data[4:8], "little")
        head = json.loads(decoder.decompress(data[20:20 + size], max_output_size=1 << 26))
        transform = next((k for k in ("fir", "dense", "rs", "ola") if k in head), "none")
        models = set()
        for op in head["ops"]:
            if op["t"] == "COPY":
                models.add(f"m={op['m']} src={op.get('src', 0)}")
                if transform == "ola" and op.get("src") == 1:
                    ola.add(i)
            else:
                models.add(op["t"])
        print(f"  block {i}: {transform}, {', '.join(sorted(models))}")
        if transform == "ola" and i not in ola:
            raise AssertionError(f"unused ola transform in block {i}")
    return ola


def benchmark(base, rust, python, region):
    root = base / "max"
    root.mkdir()
    song = root / "song.wav"
    tempo_song(song)
    original = digest(song.name, song.read_bytes())
    command(root, rust, "init")
    command(root, rust, "add", song.name)
    command(root, rust, "commit", "-m", "original")
    initial = object_bytes(root)

    edited = base / "edited.wav"
    atempo(root, song, edited, region)
    expected = digest(song.name, edited.read_bytes())
    duration = sf.info(edited).duration
    # Match tempo_test.py's streamed FLAC, including its container overhead.
    whole = len(subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(edited), "-c:a", "flac", "-f", "flac", "-"],
        stdout=subprocess.PIPE, check=True,
    ).stdout)
    label = f"partial atempo=1.06 ({region[0]}-{region[1]} s)" if region else "atempo=1.03"
    print(f"{label}: {duration:.3f} s, FFmpeg FLAC {whole} bytes", flush=True)

    # Same original object store but no sharing of newly written PCM records.
    fast = shutil.copytree(root, base / "fast")
    for effort, repo in (("fast", fast), ("max", root)):
        shutil.copyfile(edited, repo / song.name)
        args = ("add", "--effort", effort, song.name)
        if effort == "max":
            start = perf_counter()
            command(repo, rust, *args)
            elapsed = perf_counter() - start
            print(f"max add: {elapsed:.3f} s ({elapsed / duration:.4f}x)", flush=True)
            if elapsed > 3 * duration:
                raise AssertionError("Rust add --effort max exceeded 3x audio duration")
        else:
            command(repo, rust, *args)
        added = object_bytes(repo) - initial
        command(repo, rust, "commit", "-m", label)
        total = object_bytes(repo) - initial
        print(f"{effort}: add +{added} B ({100*added/whole:.3f}% of FLAC), "
              f"including commit +{total} B ({100*total/whole:.3f}% of FLAC)", flush=True)
        blocks = block_report(repo)
        print(f"  {len(blocks)} ola blocks with src:1", flush=True)
        if bool(blocks) != (effort == "max"):
            raise AssertionError(f"unexpected ola blocks for {effort}: {blocks}")
        if region and effort == "max" and region[0] // 30 + 1 not in blocks:
            raise AssertionError("the edited block did not use ola")

    command(root, python, "fsck")
    history = command(root, python, "log")
    if "original" not in history or label not in history:
        raise AssertionError(f"incomplete history\n{history}")
    for source, checksum in (("HEAD~1", original), ("HEAD", expected)):
        song.unlink()
        command(root, python, "restore", "--source", source, song.name)
        if digest(song.name, song.read_bytes()) != checksum:
            raise AssertionError(f"wrong restored WAV for {source}")
    print("Rust -> Python ola: fsck, log, restore OK (2 WAV SHA-256 checks)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    edits = parser.add_mutually_exclusive_group()
    edits.add_argument("--partial", dest="region", action="store_const", const=(30, 62),
                       help="speed up only seconds 30 to 62")
    edits.add_argument("--inside", dest="region", action="store_const", const=(10, 20),
                       help="speed up only seconds 10 to 20")
    args = parser.parse_args()
    if not os.environ.get("SERI_BIN"):
        raise SystemExit("Set SERI_BIN to the Rust seri executable.")
    rust = [str(Path(os.environ["SERI_BIN"]).resolve(strict=True))]
    with tempfile.TemporaryDirectory(prefix="seri-ola-") as tmp:
        base = Path(tmp)
        for name in ("bin", "seri"):
            shutil.copytree(REFERENCE / name, base / name,
                            ignore=shutil.ignore_patterns("__pycache__", "*.so"))
        benchmark(base, rust, [sys.executable, str(base / "bin" / "seri")], args.region)
