"""Kill the real CLI after observable writes, then reopen, fsck and retry."""
from pathlib import Path
import hashlib
import os
import subprocess
import tempfile
import time

BIN = str(Path(os.environ["SERI_BIN"]).resolve(strict=True))


def run(root, *args):
    p = subprocess.run([BIN, *args], cwd=root, capture_output=True)
    if p.returncode:
        raise RuntimeError((args, p.stderr))
    return p.stdout


def kill(root, args, started):
    p = subprocess.Popen([BIN, *args], cwd=root, stdout=subprocess.DEVNULL,
                         stderr=subprocess.PIPE)
    try:
        end = time.monotonic() + 90
        while time.monotonic() < end and p.poll() is None:
            if started():
                p.kill()
                p.wait(timeout=15)
                assert p.returncode != 0, args
                return
        raise RuntimeError(("missed interruption", args, p.poll(), p.stderr.read() if p.poll() is not None else "timeout"))
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()


def snapshot(root):
    d = root/".seri"
    paths = [d/"index", d/"HEAD", *(d/"refs").rglob("*"), d/"MERGE_HEAD", d/"MERGE_MSG"]
    paths += [p for p in root.iterdir() if p != d]
    return {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in paths if p.is_file()}


def verify(root, expected):
    # A surviving local transport child may still be closing its input pipe.
    deadline = time.monotonic()+30
    while True:
        try:
            run(root,"fsck")
            break
        except RuntimeError as err:
            if "busy" not in str(err) or time.monotonic()>deadline:
                raise
            time.sleep(.05)
    run(root,"status")
    assert snapshot(root)==expected, root
    assert not (root/".seri/transaction-v1").exists()


def init(root):
    root.mkdir()
    run(root,"init")
    run(root,"config","user.name","Test")
    run(root,"config","user.email","test@example.com")


def objects(root):
    return {p for p in (root/".seri/objects").glob("*/*") if len(p.name)==62}


def files(root, version):
    for i in range(64):
        (root/f"take{i:02}.bin").write_bytes(hashlib.shake_128(f"{version}-{i}".encode()).digest(32000+version))


def main(tmp):
    a = tmp/"a"
    init(a)
    files(a,1)
    run(a,"add",".")
    run(a,"commit","-m","base")
    run(a,"switch","-c","edit")
    files(a,2)
    old = snapshot(a)
    existing = objects(a)
    kill(a,["add","."],lambda: bool(objects(a)-existing))
    verify(a,old)
    run(a,"add",".")
    print("add OK")
    old = snapshot(a)
    existing = objects(a)
    kill(a,["commit","-m","edit"],lambda: bool(objects(a)-existing))
    verify(a,old)
    run(a,"commit","-m","edit")
    print("commit OK")
    first = a/"take00.bin"
    for args, length in [(["switch","main"],32001),
                         (["restore","--source","edit","."],32002),
                         (["merge","edit"],32002)]:
        old = snapshot(a)
        def installed():
            try:
                return first.stat().st_size==length
            except FileNotFoundError:
                return False
        kill(a,args,installed)
        verify(a,old)
        run(a,*args)
        assert first.stat().st_size==length
        if args[0]=="restore":
            run(a,"restore",".")
        print(args[0],"OK")
    files(a,3)
    run(a,"add",".")
    run(a,"restore","--staged","--worktree",".")
    old = snapshot(a)
    before = objects(a)
    kill(a,["gc","--prune-now"],lambda:bool(before-objects(a)))
    verify(a,old)
    run(a,"gc","--prune-now")
    print("gc OK")
    b = tmp/"b"
    init(b)
    run(b,"remote","add","origin",str(a))
    old = snapshot(b)
    kill(b,["fetch","origin"],lambda:bool(objects(b)))
    verify(b,old)
    run(b,"fetch","origin")
    print("fetch OK")
    c = tmp/"c"
    init(c)
    run(a,"remote","add","origin",str(c))
    old = snapshot(c)
    src = snapshot(a)
    kill(a,["push","origin","edit"],lambda:bool(objects(c)))
    verify(c,old)
    verify(a,src)
    run(a,"push","origin","edit")
    run(c,"fsck")
    print("push OK")


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as temp:
        main(Path(temp))
