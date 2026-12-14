"""Run both directions against the original CLI, in disposable repositories.

Run with SERI_BIN set to the path to a compiled Rust executable, ffmpeg on
PATH and the same Python packages as reference/bin/seri.
"""
from functools import partial
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

import numpy as np
import soundfile as sf
import zstandard as zstd


REFERENCE = Path(__file__).resolve().parents[1] / "reference"


def command(root, program, *args):
    result = subprocess.run(
        [*program, *args],
        cwd=root,
        env={**os.environ, "PYTHONUTF8": "1", "PYTHONDONTWRITEBYTECODE": "1"},
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    output = result.stdout.decode("utf-8", errors="replace")
    if result.returncode:
        raise RuntimeError(f"{result.args!r} failed ({result.returncode})\n{output}")
    return output


def check_metadata(root):
    """B.7 specifies LF on disk, including on Windows."""
    repo = root / ".seri"
    if (repo / "HEAD").read_bytes() != b"ref: refs/heads/main\n":
        raise AssertionError("expected main HEAD with a single LF")
    for path in (repo / "refs").rglob("*"):
        if path.is_file() and not re.fullmatch(rb"[0-9a-f]{64}\n", path.read_bytes()):
            raise AssertionError(f"expected ref ID with a single LF: {path}")
    for path in [repo / "config", repo / "index", *(repo / "logs").rglob("*")]:
        if path.is_file() and b"\r" in path.read_bytes():
            raise AssertionError(f"unexpected carriage return: {path}")


def fixtures():
    rng = np.random.default_rng(42)
    master = rng.integers(-(1 << 22), 1 << 22, (144000, 2), dtype=np.int32)
    binary = rng.bytes(65536)
    for version in range(2):
        # Only a short region changes. Both writers can reuse the old PCM.
        if version:
            master[24000:24240, 1] //= 2
        wave = io.BytesIO()
        sf.write(wave, master << 8, 48000, format="WAV", subtype="PCM_24")
        flac = io.BytesIO()
        sf.write(flac, master[:12345] << 8, 44100, format="FLAC", subtype="PCM_16")
        yield {
            "下書き.wav": wave.getvalue(),
            "preview.flac": flac.getvalue(),
            "project.bin": binary + bytes([version]),
        }


def digest(name, data):
    if name.endswith(".flac"):
        # B.6 permits different FLAC streams for identical samples.
        with sf.SoundFile(io.BytesIO(data)) as f:
            metadata = f"{f.samplerate}/{f.channels}/{f.subtype}/".encode()
            data = metadata + f.read(dtype="int32").tobytes()
    return hashlib.sha256(data).hexdigest()


def exercise(root, writer, reader):
    run = partial(command, root)

    run(writer, "init")
    run(writer, "config", "user.name", "相互運用")
    run(writer, "config", "user.email", "test@example.invalid")
    versions = list(fixtures())
    messages = ("first take", "second take")
    for files, message in zip(versions, messages):
        for name, data in files.items():
            (root / name).write_bytes(data)
        run(writer, "add", *files)
        run(writer, "commit", "-m", message)
        check_metadata(root)

    # Report encoding choices without mandating a particular encoder.
    encodings = []
    types = []
    for path in (root / ".seri" / "objects").glob("*/*"):
        with path.open("rb") as f:
            if f.read(4) != b"SRO1":
                raise AssertionError(f"invalid record magic: {path}")
            size = int.from_bytes(f.read(4), "little")
            header = json.loads(f.read(size))
            encodings.append(header["enc"])
            types.append(header["type"])
    if types.count("audio") < 3 or "blob" not in types:
        raise AssertionError(f"expected distinct audio and binary objects, got {types}")

    run(reader, "fsck")
    log = run(reader, "log")
    if any(message not in log for message in messages):
        raise AssertionError(f"incomplete log\n{log}")
    checks = 0
    for source, files in zip(("HEAD~1", "HEAD"), versions):
        for name in files:
            (root / name).unlink()
        run(reader, "restore", "--source", source, *files)
        for name, data in files.items():
            if digest(name, (root / name).read_bytes()) != digest(name, data):
                raise AssertionError(f"wrong bytes or samples for {source} {name}")
            checks += 1
    check_metadata(root)
    return (f"LF, fsck, log, restore OK ({checks} SHA-256 checks, "
            f"{encodings.count('delta')} delta, {encodings.count('bindelta')} bindelta)")


def tempo_song(path):
    """Reproduce reference/tests/tempo_test.py's 66 s music and noise bursts."""
    rng = np.random.default_rng(7)
    t = np.arange(66 * 48000) / 48000
    x = np.zeros_like(t)
    for _ in range(140):
        f0 = 110 * 2 ** (rng.integers(0, 36) / 12)
        start, duration = rng.uniform(0, 65), rng.uniform(0.2, 1.5)
        mask = (t >= start) & (t < start + duration)
        tt = t[mask] - start
        x[mask] += 0.15 * np.exp(-3 * tt) * (
            np.sin(2 * np.pi * f0 * tt) + 0.4 * np.sin(4 * np.pi * f0 * tt)
        )
    for start in np.cumsum(rng.uniform(0.15, 0.6, 200)):
        i = int(start * 48000)
        if i < len(x) - 4800:
            x[i:i + 4800] += 0.2 * rng.standard_normal(4800) * np.exp(-np.arange(4800) / 600)
    sf.write(path, x / np.max(np.abs(x)) * 0.5, 48000, subtype="PCM_24")


def transform_count(root, transform):
    """Count blocks with a transformed COPY in the current song.wav only."""
    def record(oid):
        path = root / ".seri" / "objects" / oid[:2] / oid[2:]
        with path.open("rb") as f:
            if f.read(4) != b"SRO1":
                raise AssertionError(f"invalid record magic: {path}")
            header = json.loads(f.read(int.from_bytes(f.read(4), "little")))
            return header, f.read()

    index = json.loads((root / ".seri" / "index").read_bytes())
    header, data = record(index["entries"]["song.wav"]["id"])
    if (header["type"], header["enc"]) != ("audio", "raw"):
        raise AssertionError("song.wav was not stored as audio")
    decoder = zstd.ZstdDecompressor()
    audio = json.loads(decoder.decompress(data, max_output_size=1 << 26))
    count = 0
    for row in audio["blocks"]:
        for oid in row:
            header, data = record(oid)
            if header["enc"] != "delta":
                continue
            if data[:4] != b"SRD1":
                raise AssertionError(f"invalid delta magic: {oid}")
            size = int.from_bytes(data[4:8], "little")
            diff = json.loads(decoder.decompress(data[20:20 + size], max_output_size=1 << 26))
            if transform in diff and any(
                op["t"] == "COPY" and op.get("src") == 1 for op in diff["ops"]
            ):
                count += 1
    return count


def tempo_noise(path):
    """A changing envelope helps the reference locate the time stretch."""
    rng = np.random.default_rng(56)
    t = np.arange(6 * 48000) / 48000
    noise = rng.standard_normal(t.size) * 0.1
    envelope = 0.02 + np.interp(t, np.arange(0, 6.5, 0.25), rng.random(26)) ** 2
    sf.write(path, noise * envelope, 48000, subtype="PCM_24")


def exercise_tempo(root, python, rust, generate, cases):
    root.mkdir()
    run = partial(command, root)
    song = root / "song.wav"
    generate(song)
    expected = {"main": digest(song.name, song.read_bytes())}
    used = set()
    run(python, "init")
    run(python, "add", song.name)
    run(python, "commit", "-m", "original")
    for branch, effect, transform in cases:
        run(["ffmpeg"], "-v", "error", "-i", song.name, "-af", effect,
            "-c:a", "pcm_s24le", "new.wav")
        run(python, "switch", "-c", branch)
        (root / "new.wav").replace(song)
        expected[branch] = digest(song.name, song.read_bytes())
        print(f"Python --effort max: encoding {branch}...", flush=True)
        run(python, "add", "--effort", "max", song.name)
        run(python, "commit", "-m", branch)
        count = transform_count(root, transform)
        if count:
            used.add(transform)
        print(f"Python --effort max: {branch}, {count} {transform} blocks", flush=True)
        run(python, "switch", "main")
        if digest(song.name, song.read_bytes()) != expected["main"]:
            raise AssertionError("reference switch did not recover the original WAV")

    check_metadata(root)
    run(rust, "fsck")
    if "original" not in run(rust, "log"):
        raise AssertionError("tempo history is incomplete")
    for branch, checksum in expected.items():
        song.unlink()
        run(rust, "restore", "--source", branch, song.name)
        if digest(song.name, song.read_bytes()) != checksum:
            raise AssertionError(f"wrong restored WAV for {branch}")
    print(f"Python -> Rust {root.name}: fsck, log, restore OK ({len(expected)} WAV SHA-256 checks)",
          flush=True)
    return used


def main():
    if not os.environ.get("SERI_BIN"):
        raise SystemExit("Set SERI_BIN to the Rust seri executable.")
    rust = [str(Path(os.environ["SERI_BIN"]).resolve(strict=True))]
    with tempfile.TemporaryDirectory(prefix="seri-interop-") as tmp:
        # The reference may build its optional native helper next to its source.
        base = Path(tmp)
        for name in ("bin", "seri"):
            shutil.copytree(REFERENCE / name, base / name,
                            ignore=shutil.ignore_patterns("__pycache__", "*.so"))
        python = [sys.executable, str(base / "bin" / "seri")]
        used = exercise_tempo(base / "tempo", python, rust, tempo_song, (
            ("varispeed", "asetrate=46560,aresample=48000", "rs"),
            ("atempo", "atempo=1.03", "ola"),
        ))
        # The size test in tempo_test.py can pass with ordinary deltas alone.
        # Exercise a second atempo input if that happened on this platform.
        if "ola" not in used:
            used |= exercise_tempo(base / "noise", python, rust, tempo_noise, (
                ("atempo-noise", "atempo=1.10", "ola"),
            ))
        for transform in ("rs", "ola"):
            if transform not in used:
                raise AssertionError(f"Python did not use {transform} with src:1 in song.wav")
        for label, writer, reader in (("Python -> Rust", python, rust), ("Rust -> Python", rust, python)):
            root = base / ("from-python" if writer == python else "from-rust")
            root.mkdir()
            print(label, exercise(root, writer, reader), flush=True)
        from format5 import exercise_update
        exercise_update(base, rust, python, command)


if __name__ == "__main__":
    main()
