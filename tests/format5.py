"""Cross-check model 7, lens, and OpenSSH signatures on disposable repositories."""
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from time import perf_counter

import numpy as np
from scipy.signal import lfilter
import soundfile as sf
import zstandard as zstd


def canonical(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def location(repo, oid):
    return repo / ".seri" / "objects" / oid[:2] / oid[2:]


def record(repo, oid):
    data = location(repo, oid).read_bytes()
    if data[:4] != b"SRO1":
        raise AssertionError("unexpected record")
    end = 8 + int.from_bytes(data[4:8], "little")
    return json.loads(data[8:end]), data[end:]


def read_object(repo, oid, kind):
    header, body = record(repo, oid)
    if (header["type"], header["enc"]) != (kind, "raw"):
        raise AssertionError(f"expected raw {kind}")
    return json.loads(zstd.ZstdDecompressor().decompress(body, max_output_size=1 << 26))


def write_object(repo, kind, value):
    """Store an independently constructed, canonical B.2 raw record."""
    data = canonical(value)
    oid = hashlib.sha256(f"{kind} {len(data)}".encode() + bytes([0]) + data).hexdigest()
    header = canonical(dict(type=kind, deps=[], enc="raw", p={}))
    path = location(repo, oid)
    path.parent.mkdir(exist_ok=True)
    payload = zstd.ZstdCompressor().compress(data)
    path.write_bytes(b"SRO1" + len(header).to_bytes(4, "little") + header + payload)
    return oid


def model_report(repo):
    entry = json.loads((repo / ".seri/index").read_bytes())["entries"]["take.wav"]
    audio = read_object(repo, entry["id"], "audio")
    if audio["lens"] != [144000, 48000] or len(audio["blocks"]) != 2:
        raise AssertionError(f"wrong lens: {audio['lens']}")
    models = []
    size = 0
    for row in audio["blocks"]:
        oid, = row
        size += location(repo, oid).stat().st_size
        header, data = record(repo, oid)
        if header["enc"] == "delta":
            n = int.from_bytes(data[4:8], "little")
            diff = json.loads(zstd.ZstdDecompressor().decompress(data[20:20+n], max_output_size=1 << 26))
            models.append(sorted({op["m"] for op in diff["ops"] if op["t"] == "COPY"}))
        else:
            models.append([])
    if not any(7 in row for row in models):
        raise AssertionError(f"no model 7 in edited audio: {models}")
    return models, size


def samples():
    rng = np.random.default_rng(1)
    t = np.arange(4*48000) / 48000
    x = 0.25 * np.sin(2*np.pi*220*t) * (1 + 0.5*np.sin(2*np.pi*0.7*t))
    x += 0.005 * lfilter([1], [1, -0.97], rng.standard_normal(t.size))
    x = np.round(x * 2**23) / 2**23
    yield "original", x
    yield "soft-clip", 0.5 * np.tanh(3*x)
    yield "asymmetric-drive", 0.55 * np.tanh(3.5*x) + 0.35*x*x


def verify_external(repo, commands, key, allowed, email, run):
    """Verify the original signature independently, then sign a fresh message."""
    ref = repo / ".seri/refs/heads/soft-clip"
    msg = read_object(repo, ref.read_text().strip(), "commit")
    sig = msg.pop("sig")
    signature = repo.parent / "signature.txt"
    signature.write_bytes(sig["value"].rstrip().encode() + b"\n")
    subprocess.run(["ssh-keygen", "-Y", "verify", "-n", "seri", "-f", allowed,
                    "-I", email, "-s", signature], input=canonical(msg), check=True)

    # Change the nominal block size only. Both readers must use the lens table.
    tree = read_object(repo, msg["tree"], "tree")
    item = next(e for e in tree["entries"] if e["name"] == "take.wav")
    audio = read_object(repo, item["id"], "audio")
    audio["block"] = 96000
    item["id"] = write_object(repo, "audio", audio)
    msg["tree"] = write_object(repo, "tree", tree)
    msg["message"] = "OpenSSH で署名した別のコミット"
    path = repo.parent / "msg.json"
    path.write_bytes(canonical(msg))
    subprocess.run(["ssh-keygen", "-Y", "sign", "-n", "seri", "-f", key, path], check=True)
    msg["sig"] = {"format": "ssh", "value": path.with_suffix(".json.sig").read_text(encoding="ascii")}
    ref.write_bytes((write_object(repo, "commit", msg) + "\n").encode())
    song = repo / "take.wav"
    expected = song.read_bytes()
    for cli in commands:
        run(repo, cli, "verify-commit", "HEAD")
        run(repo, cli, "fsck")
        song.unlink()
        run(repo, cli, "restore", "--source", "HEAD", song.name)
        if song.read_bytes() != expected:
            raise AssertionError("nonuniform block restoration failed")
    print("OpenSSH -> Rust + Python: signed commit, nonuniform lens, fsck and restore OK", flush=True)

    # B.6 readers must also handle a SHA-256 SSHSIG from another signer.
    extra = repo.parent / "second.json"
    extra.write_bytes(path.read_bytes())
    subprocess.run(["ssh-keygen", "-Y", "sign", "-n", "seri", "-O", "hashalg=sha256",
                    "-f", key, extra], check=True)
    msg["sig"]["value"] = extra.with_suffix(".json.sig").read_text(encoding="ascii")
    ref.write_bytes((write_object(repo, "commit", msg) + "\n").encode())
    for cli in commands:
        run(repo, cli, "verify-commit", "HEAD")
    print("OpenSSH SHA-256 -> Rust + Python: verify-commit OK", flush=True)


def exercise_update(base, rust, python, run):
    key = base / "test-key"
    allowed = base / "allowed_signers"
    email = "audio@example.invalid"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", email, "-f", key], check=True)
    allowed.write_bytes(email.encode() + b" " + key.with_suffix(".pub").read_bytes())
    for label, writer, reader in [("Rust", rust, python), ("Python", python, rust)]:
        repo = base / ("signed-" + label)
        repo.mkdir()
        song = repo / "take.wav"
        run(repo, writer, "init")
        for name, value in [("user.email", email), ("user.name", "録音担当"),
                            ("user.signingKey", str(key)), ("gpg.ssh.allowedSignersFile", str(allowed))]:
            run(repo, writer, "config", name, value)
        original = None
        for edit, values in samples():
            if edit != "original":
                run(repo, writer, "switch", "-c", edit)
            data = (np.round(values * 2**23).astype(np.int32) << 8)
            sf.write(song, data, 48000, subtype="PCM_24")
            expected = song.read_bytes()
            before = set((repo / ".seri/objects").glob("*/*"))
            start = perf_counter()
            run(repo, writer, "add", "--block", "3", "--effort", "fast", song.name)
            elapsed = perf_counter() - start
            added = sum(p.stat().st_size for p in set((repo / ".seri/objects").glob("*/*")) - before)
            run(repo, writer, "commit", "-S", "-m", f"履歴 {edit}")
            run(repo, reader, "verify-commit", "HEAD")
            if edit == "original":
                original = expected
            else:
                models, size = model_report(repo)
                flac = io.BytesIO()
                sf.write(flac, data, 48000, format="FLAC", subtype="PCM_24")
                print(f"{label} {edit}: models={models}, add={elapsed:.3f}s, PCM={size} B, "
                      f"add={added} B, WAV={len(expected)} B, FLAC={len(flac.getvalue())} B", flush=True)
                run(repo, writer, "tag", "-s", "-m", "検証", edit+"-tag")
                run(repo, reader, "verify-tag", edit+"-tag")
            run(repo, reader, "fsck")
            run(repo, reader, "log")
            song.unlink()
            run(repo, reader, "restore", "--source", "HEAD", song.name)
            if song.read_bytes() != expected:
                raise AssertionError("WAV changed on restore")
            if edit != "original":
                run(repo, writer, "switch", "main")
                if song.read_bytes() != original:
                    raise AssertionError("wrong original")
        print(f"{label} writer: 3 signed commits, 2 signed tags, 3 WAV checks OK", flush=True)
        if label == "Rust":
            # Select the soft-clip tree for the independent OpenSSH fixture.
            run(repo, writer, "switch", "soft-clip")
            verify_external(repo, (rust, python), key, allowed, email, run)


if __name__ == "__main__":
    from interop import REFERENCE, command
    with tempfile.TemporaryDirectory(prefix="seri-sign-") as tmp:
        base = Path(tmp)
        for name in ("bin", "seri"):
            shutil.copytree(REFERENCE / name, base / name, ignore=shutil.ignore_patterns("*.so", "__pycache__"))
        exercise_update(base, [str(Path(os.environ["SERI_BIN"]).resolve(strict=True))],
                        [sys.executable, str(base / "bin/seri")], command)
