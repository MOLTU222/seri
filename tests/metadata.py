"""Metadata-only changes across all byte-exact containers. Run with SERI_BIN."""
import json
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import zstandard
from format_roundtrip import ROOT, R, init, index, run


def edit(data, kind, label):
    data = bytearray(data)
    if kind in ("wav", "rf64", "bw64"):
        if kind == "bw64":
            data[:4] = b"BW64"
        info = b"INFOINAM" + struct.pack("<I", len(label)) + label
        data.extend(b"LIST" + struct.pack("<I", len(info)) + info)
        if kind == "wav":
            data[4:8] = struct.pack("<I", len(data) - 8)
        else:
            data[20:28] = struct.pack("<Q", len(data) - 8)
    elif kind in ("aiff", "aifc-le"):
        data.extend(b"NAME" + struct.pack(">I", len(label)) + label)
        data[4:8] = struct.pack(">I", len(data) - 8)
    elif kind == "caf":
        info = struct.pack(">I", 1) + b"title\0" + label
        data.extend(b"info" + struct.pack(">q", len(info)) + info)
    elif kind == "w64":
        # Unknown non-audio chunk with its own GUID and 8-byte alignment.
        data.extend(b"note" + data[28:40] + struct.pack("<Q", 24 + len(label)) + label)
        data.extend(bytes(-len(data) % 8))
        data[16:24] = struct.pack("<Q", len(data))
    return bytes(data)


def audio(repo, name):
    entry = index(repo)[name]
    assert entry["kind"] == "audio"
    key = entry["id"]
    b = (repo/".seri/objects"/key[:2]/key[2:]).read_bytes()
    offset = 8 + int.from_bytes(b[4:8], "little")
    return json.loads(zstandard.ZstdDecompressor().decompress(b[offset:]))


def measure(src, repo):
    for kind, filename in [
        ("wav", "wav_pcm24.wav"), ("rf64", "rf64_pcm24.wav"),
        ("bw64", "rf64_pcm24.wav"), ("w64", "w64_pcm24.w64"),
        ("aiff", "aiff_pcm24.aiff"), ("aifc-le", "aifc_sowt.aiff"),
        ("caf", "caf_pcm24.caf")
    ]:
        folder = repo/kind
        init(folder, R)
        path = folder/filename
        data = (src/filename).read_bytes()
        old, new = [edit(data, kind, label) for label in (b"Blue!\0", b"Amber\0")]
        path.write_bytes(old)
        run(folder, R, "add", filename)
        run(folder, R, "commit", "-m", "blue")
        a = audio(folder, filename)
        before = set((folder/".seri/objects").glob("*/*"))
        path.write_bytes(new)
        assert filename in run(folder, R, "status")
        run(folder, R, "add", filename)
        added = set((folder/".seri/objects").glob("*/*")) - before
        b = audio(folder, filename)
        assert a["format"]["kind"] == b["format"]["kind"] == kind
        assert a["blocks"] == b["blocks"] and a["parts"] != b["parts"]
        assert "no sample changes" in run(folder, R, "diff", "--cached")
        run(folder, R, "commit", "-m", "amber")
        run(folder, R, "fsck")
        for rev, expected in [("HEAD~1",old),("HEAD",new)]:
            run(folder, R, "restore", "--source", rev, filename)
            assert path.read_bytes() == expected
        print(kind, len(new), sum(f.stat().st_size for f in added), len(added), "OK")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        src = repo/"fixtures"
        subprocess.run([sys.executable, str(ROOT/"tests/make_formats.py"),
                        str(src)], check=True, stdout=subprocess.DEVNULL)
        measure(src, repo)
