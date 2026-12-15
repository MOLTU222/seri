"""Checks that require raw bytes, exit codes or real pipes, beyond git_compare.py."""
import datetime
import os
from pathlib import Path
import re
import subprocess as sp
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from format5 import read_object, write_object

exe = str(Path(os.environ["SERI_BIN"]).resolve(strict=True))


def check(root):
    home = root / "home"
    home.mkdir()
    repo = root / "repo"
    repo.mkdir()
    env = dict(os.environ, HOME=str(home), USERPROFILE=str(home))

    def run(*args, cwd=repo, rc=0):
        result = sp.run([exe, *args], cwd=cwd, env=env, capture_output=True, encoding="utf-8")
        assert result.returncode == rc, (args, result)
        assert "panicked" not in result.stderr
        return result

    run("init")
    assert "*.reapeaks" in (repo / ".seriignore").read_text()
    (repo / "peak.reapeaks").write_bytes(b"noise")
    assert not run("status", "-s").stdout
    assert "config --global user.name" in run("commit", "--allow-empty", "-m", "no", rc=128).stderr
    run("config", "--global", "user.name", "Global", cwd=root)
    assert (home / ".sericonfig").is_file()
    assert run("config", "user.name").stdout.strip() == "Global"
    run("config", "user.name", "Local")
    assert run("config", "user.name").stdout.strip() == "Local"
    assert run("config", "--global", "user.name").stdout.strip() == "Global"
    run("config", "--", "--global", "user.name", "Changed", rc=129)
    run("config", "test.literal", "--", "--global")
    assert run("config", "test.literal").stdout.strip() == "--global"
    assert run("config", "--global", "user.name").stdout.strip() == "Global"
    for cmd in ("branch", "tag", "log", "show", "add", "commit", "switch", "diff", "config"):
        msg = run(cmd, "--missing-flag", rc=129).stderr
        assert "error: unknown option '--missing-flag'" in msg and "usage: seri "+cmd in msg
    assert "commit" in run("comit", rc=1).stderr
    assert "commit" in run("commit", "-h", rc=129).stderr
    path = repo / "-take"
    path.write_bytes(b"test")
    run("add", "--", path.name)
    assert run("status", "-s").stdout == "A  -take\n"
    run("commit", "--message=initial")
    print("[ok] identity precedence, missing identity, ignore rules, option errors, help and --", flush=True)
    path.write_bytes(b"changed")
    assert run("status", "-s").stdout == " M -take\n"
    assert run("diff").stdout == run("diff", "HEAD").stdout == "M\t-take\n"
    assert run("diff", "--cached").stdout == ""
    run("commit", "-am", "edited")
    for args in (("-1",), ("-n1",), ("-n","1"), ("--max-count=1",)):
        log = run("log", *args, "--oneline", "--", path.name).stdout.splitlines()
        assert len(log)==1 and log[0].endswith(" edited")
    run("switch", "--detach", "main^")
    assert "HEAD detached at " in run("status").stdout
    run("switch", "-")
    assert "On branch main" in run("status").stdout
    print("[ok] diff, -am, log limits, paths, revisions and switch -", flush=True)

    folder = repo / ".seri"
    ref = folder / "refs/heads/main"
    obj = read_object(repo, ref.read_text().strip(), "commit")
    def zone(seconds):
        return datetime.datetime.fromtimestamp(seconds).astimezone().strftime("%z")
    for k in ("author","committer"):
        assert obj[k]["tz"] == zone(obj[k]["time"])
    for p in (folder / "logs/HEAD", folder / "logs/refs/heads/main"):
        for line in p.read_text(encoding="utf-8").splitlines():
            _, _, t, offset = line.split("\t",1)[0].split()
            assert offset == zone(int(t))
    date = run("log","-1").stdout
    assert re.search(r"Date:   [A-Z][a-z]{2} [A-Z][a-z]{2} \d+ \d\d:\d\d:\d\d \d{4} [+-]\d{4}",date)
    print("[ok] author, committer, HEAD and branch reflog",obj["committer"]["tz"],flush=True)

    run("clone", "repo", "clone", cwd=root)
    clone = root / "clone"
    run("fetch", cwd=clone)
    run("fetch", cwd=clone)
    run("commit", "--allow-empty", "-m", "new", cwd=clone)
    assert "ahead of 'origin/main' by 1 commit." in run("status",cwd=clone).stdout
    assert run("branch","-r",cwd=clone).stdout == "  origin/main\n"
    run("gc",cwd=clone)
    run("fsck",cwd=clone)
    print("[ok] clone, repeated fetch, branch -r, ahead, gc, fsck",flush=True)

    # Large enough that the producer cannot finish before its pipe is closed.
    obj["message"] = "pipe test\n"*150000
    ref.write_bytes((write_object(repo, "commit", obj)+"\n").encode())
    for more in (False, True) if os.name=="nt" else (False,):
        with sp.Popen([exe,"log"],cwd=repo,env=env,stdout=sp.PIPE,stderr=sp.PIPE) as proc:
            if more:
                tool = Path(os.environ["SystemRoot"])/"System32"/"more.com"
                with sp.Popen([tool],stdin=proc.stdout,stdout=sp.PIPE,stderr=sp.PIPE) as pager:
                    proc.stdout.close()
                    assert pager.stdout.read(128)
                    assert proc.poll() is None and pager.poll() is None
                    pager.terminate()
                    pager.wait(timeout=10)
            else:
                assert proc.stdout.read(128)
                proc.stdout.close()
            assert proc.wait(timeout=20)==0,proc.stderr.read()
            assert proc.stderr.read()==b""
        print("[ok] log | "+("more.com interrupted" if more else "closed reader")+" (exit 0, empty stderr)",flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="seri-cli-") as temp:
        check(Path(temp))
