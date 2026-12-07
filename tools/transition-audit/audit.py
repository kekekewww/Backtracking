"""Run only in isolated hosted runners. All fixture data are synthetic."""
import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import shutil
import subprocess
import sys
import time
import urllib.request
import uuid
import wave

case, version = sys.argv[1:3]
assert os.environ.get("GITHUB_ACTIONS") == "true" and os.environ["RUNNER_ENVIRONMENT"] == "github-hosted"
mac = case.startswith("mac-")
root = Path(os.environ["RUNNER_TEMP"]) / "audit"
root.mkdir()
ev = Path("evidence").resolve()
tools = Path(__file__).resolve().parent
files = Path("candidates").resolve()
domain = "com.backtracking.audio.capture"
marker = str(uuid.uuid4())
data = root / marker
data.mkdir()
wav = data / (marker + ".wav")
old = f"Backtracking-{version}-" + ("macOS-arm64.dmg" if mac else "Windows-x64-Setup.exe")
current = "Backtracking-0.2.3-macOS-arm64.dmg" if mac else "Backtracking-0.2.3-Windows-x64-Setup.exe"
stem = "Backtracking-update-" + ("macos-arm64" if mac else "windows-x64")
old_sha = ("da510044e883984f67f22d19658f3817e53adbd4c4c440dd6ce147a7a2125fa7" if mac else
           "6d2c45d586aec141da5647dd9800e39c9188072600ee254c2b5f6a2e40acd372")
if version == "0.2.2":
    old_sha = ("a2950fc54fcfde442016354b003e62f6c66fea4287b2d5d223ea8560574a348a" if mac else
               "dcb3291b0d2a19994b3180bb32adc2bed07c1556ddbe55664cfc9e21206ac353")
inputs = {old: old_sha}
for line in (tools / "SHA256SUMS").read_text().splitlines():
    sha, name = line.split()
    if name == current or name.startswith(stem):
        inputs[name] = sha
assert len(inputs) == 5
for ext in (".json", ".json.sig"):
    shutil.copy((tools.parent / "transition-gate" if mac else tools) / (stem + ext), files)
if not mac:
    for ext in (".json", ".json.sig"):
        name = "Backtracking-update-macos-arm64" + ext
        blob = subprocess.check_output(["git", "show", f"HEAD:tools/transition-gate/{name}"])
        (files / name).write_bytes(blob)
        inputs[name] = next(row.split()[0] for row in (tools / "SHA256SUMS").read_text().splitlines() if row.split()[1] == name)
url = f"https://github.com/kekekewww/Backtracking/releases/download/v{version}/{old}"
urllib.request.urlretrieve(url, files / old)

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def check(stage):
    print("\n==", stage)
    for name, expected in inputs.items():
        actual = digest(files / name)
        print(actual, name)
        if actual != expected:
            raise ValueError(f"Mismatch for {name}")

def run(*args, required=True):
    cmd = [str(x) for x in args]
    result = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    print(cmd, result.returncode, result.stdout.strip())
    if required:
        result.check_returncode()
    return result

check("Job inputs")
print(platform.platform(), platform.machine(), "UUID", marker)
with wave.open(str(wav), "wb") as w:
    w.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
    w.writeframes(uuid.UUID(marker).bytes * 100)
wav_hash = digest(wav)
shutil.copy2(wav, ev / wav.name)
app = root / "Applications" / "Backtracking.app"
exe = app / "Contents/MacOS/Backtracking"
mount = root / "mounted"
mount.mkdir()
app.parent.mkdir()

def install_mac(name):
    run("hdiutil", "attach", "-readonly", "-nobrowse", "-noautoopen", "-mountpoint", mount, files / name)
    try:
        run("ditto", mount / app.name, app)
    finally:
        run("hdiutil", "detach", mount)

def info():
    return plistlib.loads((app / "Contents/Info.plist").read_bytes())

def state(label):
    xml = subprocess.check_output(["defaults", "export", domain, "-"])
    (ev / (label + ".plist")).write_bytes(xml)
    full = plistlib.loads(xml)
    selected = {key: full.get(key) for key in prefs}
    print(label, "full plist", hashlib.sha256(xml).hexdigest(), "seeded", selected, "WAV", digest(wav))
    assert selected == prefs and wav_hash == digest(wav)
    if label != "M1":
        assert xml == (ev / "M1.plist").read_bytes(), "Full exported preference domain changed"

def normal_launch(label):
    run("open", "-n", app)
    time.sleep(12)
    result = run("pgrep", "-fx", exe)
    assert len(result.stdout.split()) == 1
    run("kill", "-TERM", result.stdout.strip())
    time.sleep(1)
    state(label)

def fingerprint(label):
    rows = [f"{digest(p)}  {p.relative_to(app)}" for p in sorted(app.rglob("*")) if p.is_file()]
    out = ev / (label + ".sha256")
    out.write_text("\n".join(rows) + "\n")
    print(label, digest(out), info()["CFBundleShortVersionString"])
    return rows

def helper(zero=False):
    label = "M5" if zero else "M2"
    check(label)
    start = fingerprint(label + "-before")
    txn = root / label
    txn.mkdir()
    for ext in (".zip", ".json", ".json.sig"):
        shutil.copy(files / (stem + ext), txn)
    if zero:
        (txn / (stem + ".json.sig")).write_bytes(bytes(64))
    binary = txn / "BacktrackingUpdater"
    shutil.copy2(exe, binary)
    dead = subprocess.Popen(["true"])
    dead.wait()
    (txn / "transaction.json").write_text(json.dumps(dict(installedApp=app.as_uri()+"/", previousVersion=version,
        nextVersion="0.2.3", parentPID=dead.pid, notes="Isolated transition validation")))
    with (ev / (label + "-helper-output.txt")).open("wb") as log:
        result = subprocess.run([binary, "--backtracking-apply-update", txn], stdout=log, stderr=subprocess.STDOUT, timeout=90)
    print("helper exit", result.returncode)
    time.sleep(3)
    child = run("pgrep", "-fx", str(exe) + " --backtracking-skip-update", required=False)
    if child.returncode:
        child = run("pgrep", "-fx", str(exe) + " --backtracking-update-recovery " + str(txn), required=False)
    print("old-version restart observed", bool(child.stdout.strip()), "transaction consumed", not txn.exists())
    assert not txn.exists() and start == fingerprint(label + "-after") and info()["CFBundleShortVersionString"] == version
    assert child.returncode == 0
    for pid in child.stdout.split():
        run("kill", "-TERM", pid)
    time.sleep(1)
    state(label + "-state")

def quarantine():
    check("M3 synthetic browser-style quarantine")
    dmg = files / current
    tag = f"0083;{int(time.time()):x};Backtracking-Audit;{marker}"
    run("xattr", "-w", "com.apple.quarantine", tag, dmg)
    run("xattr", "-l", dmg)
    run("spctl", "-a", "-t", "open", "--context", "context:primary-signature", "-vv", dmg, required=False)
    install_mac(current)
    # Preserve all inherited attributes and ensure this dedicated test specimen carries quarantine.
    if run("xattr", "-p", "com.apple.quarantine", app, required=False).returncode:
        run("xattr", "-w", "com.apple.quarantine", tag, app)
    run("xattr", "-l", app)
    run("spctl", "-a", "-t", "execute", "-vv", app, required=False)
    with (ev / "launchservices.txt").open("wb") as output:
        launch = subprocess.Popen(["open", "-n", app], stdout=output, stderr=subprocess.STDOUT)
        time.sleep(15)
        print("LaunchServices exit after 15 seconds", launch.poll())
    process = run("pgrep", "-fl", "Contents/MacOS/Backtracking", required=False)
    print("process observation after 15 seconds", process.returncode)
    run("xattr", "-l", app)
    result = subprocess.run(["/usr/bin/log", "show", "--last", "1m", "--style", "compact",
                             "--predicate", 'process == "syspolicyd"'], capture_output=True)
    (ev / "syspolicyd.txt").write_bytes(result.stdout + result.stderr)

if mac:
    run("sw_vers")
    run("spctl", "--status")
    run("csrutil", "status")
    if case == "mac-quarantine":
        quarantine()
        sys.exit(0)
    check("M1 official old application")
    install_mac(old)
    assert info()["CFBundleShortVersionString"] == version
    prefs = dict(updatePreference="automatic", retainSilence=True, showsBars=True, alwaysOnTop=True,
                 forceMonoExport=True, outputCleanupDays=7, savedDirectory=str(data), outputDirectory=str(data),
                 btVerifyMarker=marker)
    for key, value in prefs.items():
        kind = {bool: "-bool", int: "-int", str: "-string"}[type(value)]
        run("defaults", "write", domain, key, kind, str(value))
    normal_launch("M1")
    if case == "mac-helper":
        helper()
        helper(zero=True)
    else:
        check("M4 independent standard runner migration")
        app.rename(root / "old.app")
        install_mac(current)
        assert info()["CFBundleShortVersionString"] == "0.2.3"
        assert info()["BacktrackingUpdatePublicKey"] == Path("desktop/update-public-key.hex").read_text().strip()
        run("codesign", "--verify", "--deep", "--strict", app)
        run("lipo", exe, "-verify_arch", "arm64")
        run("ditto", "-x", "-k", files / (stem + ".zip"), root / "zip")
        run("diff", "-qr", app, root / "zip" / app.name)
        fingerprint("M4-final")
        for n in (1, 2):
            check(f"M4 launch {n}")
            normal_launch(f"M4-{n}")
else:
    run("pwsh", "-NoProfile", "-File", tools / "windows.ps1", files, root, ev, marker, version)
