"""Use only with a small disposable volume. CI mounts a private 48 MiB tmpfs."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from interruption import BIN, init, run, snapshot


def exhaust(volume, root, args, preserve):
    before = snapshot(root)
    free = shutil.disk_usage(volume).free
    assert 2 << 20 < free < 128 << 20, free
    pad = volume/"padding"
    with pad.open("xb") as out:
        for _ in range((free >> 20)-1):
            out.write(bytes(1 << 20))
    try:
        result = subprocess.run([BIN,*args],cwd=root,capture_output=True)
        assert result.returncode and b"disk full" in result.stderr.lower(),result.stderr
        assert snapshot(root)==before
        assert preserve()
        leftover = [p for p in volume.rglob("*") if p.name.endswith(".tmp") or
                    p.name.startswith((".seri-clone-", "transaction-v1", "starting-", "retired-", "incoming-"))]
        assert not leftover, leftover
    finally:
        pad.unlink()
    run(root,"fsck")
    print(args[0], "ENOSPC, state and cleanup OK",flush=True)


def main(mount):
    assert os.path.ismount(mount) and shutil.disk_usage(mount).total <= 128 << 20
    with tempfile.TemporaryDirectory(dir=mount) as tmp:
        volume=Path(tmp)
        root=volume/"work"
        init(root)
        song=root/"asset.bin"
        song.write_bytes(b"keep")
        run(root,"add",".")
        run(root,"commit","-m","initial")
        data=os.urandom(5 << 20)
        song.write_bytes(data)
        exhaust(volume,root,["add",song.name],lambda:song.read_bytes()==data)
        run(root,"add",song.name)
        run(root,"commit","-m","large")
        song.write_bytes(b"unsaved")
        exhaust(volume,root,["restore",song.name],lambda:song.read_bytes()==b"unsaved")
        run(root,"restore",song.name)
        assert song.read_bytes()==data
        clone=volume/"clone"
        clone.mkdir()
        exhaust(volume,root,["clone",str(root),str(clone)],lambda:clone.is_dir() and not list(clone.iterdir()))
        run(root,"clone",str(root),str(clone))
        assert (clone/song.name).read_bytes()==data
        run(clone,"fsck")


if __name__=="__main__":
    main(Path(sys.argv[1]).resolve(strict=True))
