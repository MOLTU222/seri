"""Compare the default EQ encoders on the real e2e warm/bright commits.

Run with SERI_BIN pointing to the Rust release executable. Each invocation
uses a temporary repository. The reference e2e.py stays unchanged.
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys
import subprocess
import tempfile

import zstandard


REFERENCE = Path(__file__).resolve().parents[1] / "reference"


def records(repo):
    return set((repo / ".seri" / "objects").glob("*/*"))


def pcm_statistics(added):
    pcm_bytes = 0
    models = []
    for file in sorted(added):
        with file.open("rb") as stream:
            if stream.read(4) != b"SRO1":
                raise ValueError("bad record")
            header = json.loads(stream.read(int.from_bytes(stream.read(4), "little")))
            if header["type"] != "pcm":
                continue
            pcm_bytes += file.stat().st_size
            if header["enc"] == "delta":
                if stream.read(4) != b"SRD1":
                    raise ValueError("bad delta")
                size = int.from_bytes(stream.read(4), "little")
                stream.read(12)
                diff = json.loads(zstandard.ZstdDecompressor().decompress(stream.read(size)))
                models.append(sorted({str(op.get("m", "ADD")) for op in diff["ops"]}))
            else:
                models.append([header["enc"]])
    return pcm_bytes, models


def measure(label, cmd):
    # Reuse the supplied fixture and its exact commands up to the second
    # EQ commit. No need to run the later destructive test in this benchmark.
    spec = importlib.util.spec_from_file_location("e2e", REFERENCE / "tests" / "e2e.py")
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)
    fixture.CMD = cmd
    cli = fixture.seri
    hashes = {}

    class Done(Exception):
        pass

    with tempfile.TemporaryDirectory(prefix="seri-eq-") as temp:
        repo = Path(temp) / "repo"
        fixture.W = str(repo)
        mix = repo / "mix.wav"

        def capture(*args, **kwargs):
            kwargs["show"] = False
            if args[0] == "merge":
                raise Done
            if args[0] != "commit" or "-a" not in args:
                return cli(*args, **kwargs)
            branch = (repo / ".seri" / "HEAD").read_text().strip().split("/")[-1]
            digest = hashlib.sha256(mix.read_bytes()).digest()
            before = records(repo)
            result = cli(*args, **kwargs)
            added = records(repo) - before
            size = sum(path.stat().st_size for path in added)
            pcm, models = pcm_statistics(added)
            mix.unlink()
            cli("restore", "--source", "HEAD", "mix.wav", show=False)
            if hashlib.sha256(mix.read_bytes()).digest() != digest:
                raise AssertionError(f"{label} {branch}: restore mismatch")
            if label == "Rust":
                python = [sys.executable, str(REFERENCE / "bin" / "seri")]
                subprocess.run([*python, "fsck"], cwd=repo, check=True)
                mix.unlink()
                subprocess.run([*python, "restore", "--source", "HEAD", "mix.wav"],
                               cwd=repo, check=True)
                if hashlib.sha256(mix.read_bytes()).digest() != digest:
                    raise AssertionError(f"Python cannot restore Rust {branch}")
            hashes[branch] = digest
            wav = mix.stat().st_size
            print(f"{label} {branch}: WAV={wav} new PCM={pcm} ({100*pcm/wav:.3f}%) "
                  f"all new objects={size} ({100*size/wav:.3f}%) models={models}", flush=True)
            return result

        fixture.seri = capture
        try:
            fixture.main()
        except Done:
            pass
        if set(hashes) != {"warm", "bright"} or fixture.FAIL:
            raise AssertionError(f"unexpected EQ fixture result {hashes.keys()} {fixture.FAIL}")
    return hashes


if __name__ == "__main__":
    rust = [str(Path(os.environ["SERI_BIN"]).resolve(strict=True))]
    py = [sys.executable, str(REFERENCE / "bin" / "seri")]
    if measure("Python", py) != measure("Rust", rust):
        raise AssertionError("EQ WAV inputs differ")
