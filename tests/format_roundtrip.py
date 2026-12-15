"""SERI_BIN=release/seri python tests/format_roundtrip.py (both CLIs, all format fixtures)."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import struct
import numpy as np
import soundfile as sf

ROOT = Path(__file__).resolve().parents[1]
R = [os.environ["SERI_BIN"]]
P = [sys.executable, str(ROOT / "reference/bin/seri")]
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"


def run(path, program, *args):
    p = subprocess.run(program + list(args), cwd=path, capture_output=True)
    if p.returncode:
        raise RuntimeError((args, p.stdout, p.stderr))
    return p.stdout.decode("utf8")


def init(path, cli):
    path.mkdir()
    run(path, cli, "init")
    run(path, cli, "config", "user.name", "Test")
    run(path, cli, "config", "user.email", "test@example.com")


def index(path):
    return json.loads((path/".seri/index").read_bytes())["entries"]


def formats(tmp):
    src = tmp/"src"
    init(src, R)
    subprocess.run([sys.executable, str(ROOT/"tests/make_formats.py"), str(src)],
                   check=True, stdout=subprocess.DEVNULL)
    files = sorted(f for f in src.iterdir() if f.is_file() and f.name != ".seriignore")
    run(src, R, "add", ".")
    entries = index(src)
    for f in files:
        kind = "blob" if "ulaw" in f.name or "alaw" in f.name or f.suffix == ".flac" else "audio"
        assert entries[f.name]["kind"] == kind, f.name
    run(src, R, "commit", "-m", "formats")
    clone = tmp/"clone"
    run(tmp, R, "clone", str(src), str(clone))
    assert len(files)==30 and all((clone/f.name).read_bytes()==f.read_bytes() for f in files)
    print("default clone 30/30 byte-exact",flush=True)
    (src/".seriattributes").write_text("*.flac samples\n")
    names=[f.name for f in files if f.suffix==".flac"]
    run(src,R,"add","--renormalize",*names)
    assert all(index(src)[name]["kind"]=="audio" for name in names)
    run(src,R,"commit","-m","opt in")
    run(tmp,R,"clone",str(src),str(tmp/"samples"))
    for name in names:
        a,rate=sf.read(src/name,dtype="int32")
        b,other=sf.read(tmp/"samples"/name,dtype="int32")
        assert rate==other and np.array_equal(a,b)
    print("opt-in FLAC 2/2 samples",flush=True)
    return src


def cross(tmp, src, author, reader):
    path = tmp/("rust" if author == R else "python")
    init(path, author)
    files = ["rf64_f64.wav","w64_pcm24.w64","aifc_sowt.aiff","caf_f64.caf","wavex_valid20.wav"]
    for name in files:
        shutil.copyfile(src/name, path/name)
    bw = bytearray((src/"rf64_pcm24.wav").read_bytes())
    bw[:4] = b"BW64"
    (path/"bw.wav").write_bytes(bw)
    files.extend(["bw.wav","take.wav"])
    x = np.random.default_rng(111).uniform(-0.5,0.5,48000).astype("float32")
    sf.write(path/"take.wav",x,48000,subtype="FLOAT")
    run(path,author,"add",".")
    run(path,author,"commit","-m","base")
    sf.write(path/"take.wav",x*0.75,48000,subtype="FLOAT")
    run(path,author,"add","take.wav")
    run(path,author,"commit","-m","gain")
    assert any(b'"fdelta"' in f.read_bytes()[:512] for f in (path/".seri/objects").glob("*/*"))
    (path/".seriattributes").write_text("*.w64 -audio\n")
    run(path,author,"add","--renormalize",files[1])
    run(path,author,"commit","-m","repack")
    run(path,reader,"fsck")
    assert "renormalized" in run(path,reader,"diff","HEAD~1","HEAD")
    expected = {n:(path/n).read_bytes() for n in files}
    for n in files:
        (path/n).unlink()
    run(path,reader,"restore","--source","HEAD",*files)
    assert all((path/n).read_bytes()==expected[n] for n in files)
    run(path,reader,"restore","--source","HEAD~1",files[1])
    assert (path/files[1]).read_bytes()==expected[files[1]]
    print(path.name,"writer, other reader OK",flush=True)


def metadata(tmp, src):
    """Change only a title. Neither edit changes any PCM sample."""
    path = tmp/"metadata"
    init(path, R)
    wav = path/"track.wav"
    flac = path/"track.flac"
    shutil.copyfile(src/"wav_pcm16.wav", wav)
    shutil.copyfile(src/"flac16.flac", flac)
    run(path,R,"add",".")
    run(path,R,"commit","-m","music")
    original = index(path)
    pcm = [sf.read(f,dtype="int32")[0] for f in (wav,flac)]
    def title(label):
        data=bytearray((src/"flac16.flac").read_bytes())
        pos=4
        while True:
            last=bool(data[pos]&128)
            tag=data[pos]&127
            end=pos+4+int.from_bytes(data[pos+1:pos+4],"big")
            if tag==4 or last:
                item=b"TITLE="+label
                body=struct.pack("<I",4)+b"Test"+struct.pack("<II",1,len(item))+item
                block=bytes([4|(128 if last else 0)])+len(body).to_bytes(3,"big")+body
                if tag==4:
                    data[pos:end]=block
                else:
                    data[pos]&=127
                    data[end:end]=block
                flac.write_bytes(data)
                return
            pos=end
    title(b"Blue")
    data=bytearray(wav.read_bytes())
    data.extend(b"LIST"+struct.pack("<I",18)+b"INFOINAM"+struct.pack("<I",6)+b"Blue!"+bytes(1))
    data[4:8]=struct.pack("<I",len(data)-8)
    wav.write_bytes(data)
    for f,a in zip((wav,flac),pcm):
        assert np.array_equal(sf.read(f,dtype="int32")[0],a)
    status=run(path,R,"status")
    assert wav.name in status and flac.name in status,status
    run(path,R,"add",wav.name,flac.name)
    current=index(path)
    assert original[flac.name]["id"]!=current[flac.name]["id"]
    assert original[wav.name]["id"]!=current[wav.name]["id"]
    (path/".seriattributes").write_text("*.flac exact-bytes\n")
    run(path,R,"add","--renormalize",flac.name)
    assert index(path)[flac.name]["id"] == current[flac.name]["id"]
    (path/".seriattributes").unlink()
    run(path,R,"commit","-m","archive")
    def files():
        return set((path/".seri/objects").glob("*/*"))
    prior=files()
    blue=flac.read_bytes()
    title(b"Amber")
    assert flac.name in run(path,R,"status")
    amber=flac.read_bytes()
    run(path,R,"add",flac.name)
    extra=files()-prior
    print("default FLAC",len(blue),"to",len(amber),"new objects",sum(p.stat().st_size for p in extra),
          [json.loads(b[8:8+int.from_bytes(b[4:8],"little")])["enc"] for b in map(Path.read_bytes,extra)],flush=True)
    run(path,R,"commit","-m","title")
    for rev,expected in [("HEAD~1",blue),("HEAD",amber)]:
        run(path,R,"restore","--source",rev,flac.name)
        assert flac.read_bytes()==expected
    print("title-only edit: WAV tracked, default FLAC tracked, FLAC exact-bytes tracked",flush=True)


def history(tmp,src):
    path=tmp/"history"
    init(path,R)
    def cli(*args):
        return run(path,R,*args)
    name="song.wav"
    song=path/name
    original=(src/"wav_pcm16.wav").read_bytes()
    changed=original[:-1]+bytes([original[-1]^1])
    song.write_bytes(original)
    cli("add",name)
    cli("commit","-m","recording")
    cli("switch","-c","repacked")
    rule=path/".seriattributes"
    rule.write_text("*.wav -audio\n")
    cli("add","--renormalize",name)
    rule.unlink()
    for args in [("diff","--cached"), ("diff","HEAD"), ("diff","--cached","--stat")]:
        assert "renormalized" in cli(*args)
    cli("commit","-m","repack")
    assert "repack" not in cli("log","--oneline","--",name)
    song.write_bytes(changed)
    cli("switch","main")
    assert song.read_bytes()==changed and "modified" in cli("status")
    cli("commit","-am","music")
    cli("merge","repacked","-m","merge")
    assert song.read_bytes()==changed
    cli("switch","-c","deleted","HEAD~1~1")
    cli("rm",name)
    cli("commit","-m","remove")
    cli("merge","repacked","-m","prefer delete")
    assert not song.exists()
    cli("fsck")
    print("diff, path log, dirty switch, change/delete vs repack OK",flush=True)


def writing(tmp):
    path = tmp/"busy"
    init(path,R)
    (path/"base").write_bytes(b"ok")
    run(path,R,"add","base")
    before = (path/".seri/index").read_bytes()
    wav = path/"busy.wav"
    sf.write(wav, np.zeros(12_000_000,dtype="int16"),48000,subtype="PCM_16")
    proc = subprocess.Popen(R+["add",wav.name],cwd=path,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
    while proc.poll() is None:
        with wav.open("ab") as out:
            out.write(bytes(128))
        time.sleep(0.003)
    _, err = proc.communicate()
    assert proc.returncode and b"changed while" in err, err
    assert before == (path/".seri/index").read_bytes()
    print("writer rejected, index unchanged")


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as temp:
        root=Path(temp)
        writing(root)
        original=formats(root)
        metadata(root,original)
        history(root,original)
        cross(root,original,R,P)
        cross(root,original,P,R)
