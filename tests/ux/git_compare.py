"""Run the same commands with git and seri side by side and print both outputs.

    python git_compare.py scenario-1.txt            (SERI_BIN = path of seri, default "seri")

Lines of a scenario:
    <args>              run "git <args>" and "seri <args>" in work/
    [dir] <args>        run in another folder (relative to the test root, e.g. [.] or [clone2])
    !copy SRC DST       copy an audio file made by make_audio.py into work/ (DST may be ../clone2/x)
    # ...               comment
Fixed: TZ (Asia/Tokyo where supported), a fresh HOME with user.name/email for both tools.
"""
import os, re, shlex, shutil, subprocess, sys, tempfile

SERI = os.environ.get('SERI_BIN', 'seri')
HERE = os.path.dirname(os.path.abspath(__file__))
scratch = tempfile.TemporaryDirectory(prefix='seri-ux-')
root = scratch.name
audio = os.path.join(root, 'audio')
subprocess.run([sys.executable, os.path.join(HERE, 'make_audio.py'), audio], check=True)
home = os.path.join(root, 'home'); os.makedirs(home)
open(os.path.join(home, '.gitconfig'), 'w').write('[user]\n\tname = Recorder\n\temail = recorder@example.invalid\n[init]\n\tdefaultBranch = main\n')
with open(os.path.join(home, '.sericonfig'), 'w', newline='\n') as config:
    config.write('[user]\n\tname = Recorder\n\temail = recorder@example.invalid\n')
env = dict(os.environ, TZ='Asia/Tokyo', HOME=home, USERPROFILE=home, GIT_CONFIG_NOSYSTEM='1', LANG='C.UTF-8')
# Keep "git help commit" in the console on Windows, without launching a browser.
if os.name == 'nt':
    env.update(GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='help.format', GIT_CONFIG_VALUE_0='man',
               GIT_MAN_VIEWER='man', GIT_PAGER='cat')
for side in ('git', 'seri'):
    os.makedirs(os.path.join(root, side, 'work'))

def run(cwd, args):
    for side in ('git', 'seri'):
        exe = 'git' if side == 'git' else SERI
        d = os.path.join(root, side, cwd)
        if not os.path.isdir(d):
            print(f'--- {side} {args}  [folder {cwd} missing]'); continue
        p = subprocess.run([exe] + shlex.split(args), cwd=d, env=env, capture_output=True, text=True,
                           encoding='utf-8', errors='replace')
        print(f'--- {side} {args}  [rc={p.returncode}]')
        def lines(stream):
            for path in (root, root.replace('\\', '/')):
                stream = re.sub(re.escape(path), '<tmp>', stream, flags=re.IGNORECASE)
            return stream.rstrip().splitlines()
        for l in lines(p.stdout)[:30]: print(('  ' + l).rstrip())
        for l in lines(p.stderr)[:15]: print(('  ERR ' + l).rstrip())
    print()

for line in open(sys.argv[1], encoding='utf-8'):
    line = line.strip()
    if not line or line.startswith('#'): continue
    if line.startswith('!copy '):
        src, dst = line.split()[1:3]
        for side in ('git', 'seri'):
            target = os.path.normpath(os.path.join(root, side, 'work', dst))
            if os.path.isdir(os.path.dirname(target)): shutil.copy(os.path.join(audio, src), target)
        continue
    cwd = 'work'
    if line.startswith('['):
        cwd, line = line[1:].split(']', 1); line = line.strip()
    print('########', line)
    run(cwd, line)
scratch.cleanup()
