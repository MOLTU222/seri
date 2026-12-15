"""Check tag updates in both directions over a local B.9 pipe, without SSH."""
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile


def read_ref(path):
    raw = path.read_bytes()
    if not re.fullmatch(rb"[0-9a-f]{64}\n", raw):
        raise AssertionError(f"expected ref ID with a single LF: {path}")
    return raw


def check(label, writer, receiver):
    with tempfile.TemporaryDirectory(prefix="seri-tag-interop-") as tmp:
        base = Path(tmp)
        repo = base / "writer"
        repo.mkdir()
        # Only run the other implementation locally. No network or SSH daemon.
        (repo / "mock.sh").write_bytes(
            b'#!/bin/sh\n[ "$1" = studio ] || exit 2\nexec sh -c "$2"\n'
        )
        env = dict(os.environ, SERI_SSH="sh mock.sh", SERI_REMOTE_COMMAND=shlex.join(receiver),
                   PYTHONUTF8="1", PYTHONDONTWRITEBYTECODE="1")

        def run(*args, program=writer, ok=True):
            result = subprocess.run([*program, *args], cwd=repo, env=env, capture_output=True)
            if (result.returncode == 0) != ok:
                raise AssertionError(f"{label} {args}: {result.stdout} {result.stderr}")

        run("init")
        run("config", "user.name", "Test Recorder")
        run("init", "--bare", "../shared", program=receiver)
        run("remote", "add", "origin", "studio:../shared")
        (repo / "session.txt").write_text("take1", encoding="utf-8")
        run("add", "session.txt")
        run("commit", "-m", "first")
        run("tag", "-m", "memo", "v1")
        run("push", "origin", "v1")
        local = repo / ".seri/refs/tags/v1"
        remote = base / "shared/refs/tags/v1"
        original = read_ref(local)
        if read_ref(remote) != original or (base / "shared/refs/heads/main").exists():
            raise AssertionError("single tag push sent the wrong ref")
        run("tag", "-f", "v1")
        run("push", "origin", "v1", ok=False)
        if read_ref(remote) != original:
            raise AssertionError("rejected push moved the tag")
        run("push", "--force", "origin", "v1")
        changed = read_ref(local)
        if changed == original or read_ref(remote) != changed:
            raise AssertionError("forced replacement failed")
        run("push", "--delete", "origin", "v1")
        if remote.exists() or not local.is_file():
            raise AssertionError("delete affected the wrong tag")
        print(f"{label}: single push, rejection, force, delete OK", flush=True)


if __name__ == "__main__":
    rust = [Path(os.environ["SERI_BIN"]).resolve(strict=True).as_posix()]
    python = [Path(sys.executable).as_posix(),
              (Path(__file__).resolve().parents[1] / "reference/bin/seri").as_posix()]
    check("Rust -> Python", rust, python)
    check("Python -> Rust", python, rust)
