import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import urllib.request
import uuid
import wave
from probe import graphics, windows

assert os.environ['RUNNER_ENVIRONMENT'] == 'github-hosted' and sys.platform == 'win32'
previous = sys.argv[1]
record = Path('evidence')
record.mkdir(exist_ok=True)
def save(name,value):
    (record/(name+'.json')).write_text(json.dumps(value,indent=2),encoding='utf-8')
def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()
render = graphics()
save('opengl',render)
print(render,flush=True)
assert 'llvmpipe' in render['renderer'].lower() and '26.3.1' in render['version']
root = Path(os.environ['RUNNER_TEMP'])/'ordinary-boot'
root.mkdir()
dst = root/'Install'
exe = dst/'Backtracking.exe'
files = Path('candidates')
sums = dict(line.split()[::-1] for line in Path('tools/transition-audit/SHA256SUMS').read_text().splitlines())
new = files/'Backtracking-0.2.3-Windows-x64-Setup.exe'
payload = files/'Backtracking-update-windows-x64.exe'
assert sha(new)==sums[new.name] and sha(payload)==sums[payload.name]
def install(path):
    subprocess.run([path.resolve(),'/S','/VST3=0','/CLAP=0','/D='+str(dst)],check=True)
def boot(label):
    p = subprocess.Popen([exe])
    samples = []
    try:
        for instant in (2,12):
            time.sleep(2 if instant==2 else 10)
            assert p.poll() is None
            rows = windows(p.pid)
            samples.append(dict(seconds=instant,windows=rows))
            save(label,dict(command=[str(exe)],sha256=sha(exe),pid=p.pid,samples=samples))
        for sample in samples:
            rows = sample['windows']
            assert not any(r['window_class']=='#32770' for r in rows), rows
            assert any(r['window_class']=='Window Class' and r['title']=='Backtracking' and
                       r['width']>20 and r['height']>20 for r in rows), rows
    finally:
        if p.poll() is None:
            p.terminate()
        p.wait(timeout=10)
paths = []
def snapshot(label):
    data = {str(p):sha(p) for p in paths}
    save(label,data)
    return data
if previous != 'fresh':
    old = files/f'Backtracking-{previous}-Windows-x64-Setup.exe'
    urllib.request.urlretrieve(f'https://github.com/kekekewww/Backtracking/releases/download/v{previous}/{old.name}',old)
    assert sha(old)=={'0.2.1':'6d2c45d586aec141da5647dd9800e39c9188072600ee254c2b5f6a2e40acd372',
                      '0.2.2':'dcb3291b0d2a19994b3180bb32adc2bed07c1556ddbe55664cfc9e21206ac353'}[previous]
    install(old)
    profile = Path(os.environ['LOCALAPPDATA'])/'Backtracking'
    saved, output = root/'saved', root/'output'
    token = uuid.uuid4()
    for d in (saved,output,profile/'Settings',profile/'Updates'):
        d.mkdir(parents=True,exist_ok=True)
    for k,v in {'history-seconds':'60','show-level-meters':'0','retain-silence':'1','always-on-top':'1',
                'show-bar-lines':'1','wav-force-mono':'1','output-folder-cleanup-days':'7',
                'saved-snapshots-folder':str(saved),'output-folder':str(output)}.items():
        file = profile/'Settings'/k
        file.write_text(v)
        paths.append(file)
    for file,value in [(profile/'Updates/policy.json','{"mode":"automatic","skipped":null}'),(saved/'marker.txt',str(token))]:
        file.write_text(value)
        paths.append(file)
    for folder in (saved,output):
        file = folder/(str(token)+'.wav')
        with wave.open(str(file),'wb') as audio:
            audio.setparams((1,2,8000,0,'NONE','not compressed'))
            audio.writeframes(token.bytes*100)
        paths.append(file)
    before = snapshot('seeded')
    boot('old-launch')
    assert snapshot('before-install')==before
install(new)
assert sha(exe)==sha(payload)
info=(dst/'BUILD-INFO.txt').read_text()
assert 'Setup 0.2.3' in info and 'd7ae0618af7b9dda2ed0503e2f480886190dd568' in info
save('inputs',dict(setup=sha(new),exe=sha(exe),previous=previous,build=info))
if paths:
    assert snapshot('after-install')==before
for n in (1,2):
    boot(f'launch-{n}')
    if paths:
        assert snapshot(f'after-launch-{n}')==before
