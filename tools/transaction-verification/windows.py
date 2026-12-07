"""Exercise the shipped helper protocol in a disposable Windows user profile."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import uuid

assert os.environ["RUNNER_ENVIRONMENT"] == "github-hosted" and sys.platform == "win32"
root = Path(os.environ["RUNNER_TEMP"]) / "transaction-integration"
root.mkdir(exist_ok=True)
evidence = Path("txn-evidence").resolve()
evidence.mkdir(exist_ok=True)
source = Path("fixture-source")
candidate = Path("candidates/Backtracking-update-windows-x64.exe")
receipt = Path("tools/transition-audit/Backtracking-update-windows-x64.json")
signature = receipt.with_suffix(".json.sig")
sums = {name: sha for sha, name in (line.split() for line in
        Path("tools/transition-audit/SHA256SUMS").read_text().splitlines())}
old_key = (source / "desktop/update-public-key.hex").read_text().strip()
new_key = Path("desktop/update-public-key.hex").read_text().strip()
assert old_key != new_key

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def check_inputs():
    values = {p.name: sha(p) for p in (candidate, receipt, signature)}
    print("Signed inputs", values, flush=True)
    assert all(sums[name] == value for name, value in values.items())
    doc = json.loads(receipt.read_bytes())
    assert doc["version"] == "0.2.3" and doc["size"] == candidate.stat().st_size
    assert doc["sha256"] == values[candidate.name]
    return values

def save(path, data):
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding="utf-8")

def build():
    inputs = check_inputs()
    assert subprocess.check_output(["git","-C",source,"rev-parse","HEAD"], text=True).strip() == "0e06578a75cc47cafe6932e91196cdf1a2d3fe95"
    # Mirror the existing error to the runner before the ordinary desktop error dialog.
    # Keep the helper, parent-image check, signature verification, swap and boot code intact.
    main = source / "desktop/windows/src/main.rs"
    text = main.read_text(encoding="utf-8")
    needle = "    if let Err(error) = result {"
    assert text.count(needle) == 1
    main.write_text(text.replace(needle, needle + '''
        if let Some(path) = std::env::var_os("BT_FIXTURE_ERROR_FILE") {
            let _ = std::fs::write(path, error.to_string());
        }'''), encoding="utf-8")
    fixtures = {}
    for label, key in (("trusted", new_key), ("old", old_key)):
        env = dict(os.environ, BACKTRACKING_UPDATE_PUBLIC_KEY=key)
        subprocess.run(["cargo","build","--locked","--release","--manifest-path",
                        source / "desktop/windows/Cargo.toml"], env=env, check=True)
        binary = root / (label + ".exe")
        shutil.copy2(source / "desktop/windows/target/release/Backtracking.exe", binary)
        assert key.encode() in binary.read_bytes()
        fixtures[label] = dict(sha256=sha(binary),public_key=key)
    assert fixtures["old"]["sha256"] != fixtures["trusted"]["sha256"]
    diff = subprocess.check_output(["git","-C",source,"diff","--","desktop/windows/src/main.rs"])
    (evidence / "fixture-diagnostic.diff").write_bytes(diff)
    save(evidence / "inputs.json", dict(fixtures=fixtures,inputs=inputs,fixture_version="0.2.2",
         candidate_build="d7ae0618af7b9dda2ed0503e2f480886190dd568",run=os.environ["GITHUB_RUN_ID"]))

def until(predicate, seconds, label):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.1)
    raise RuntimeError("Timed out: " + label)

def snapshot(directory):
    return {str(p.relative_to(directory)): sha(p) for p in directory.rglob("*") if p.is_file()}

def boot_process(target):
    # Query only the process running the exact target executable after its original PID exited.
    env = dict(os.environ, BT_QUERY_TARGET=str(target))
    result = subprocess.check_output(["pwsh","-NoProfile","-Command",
        'Get-CimInstance Win32_Process -Filter "Name=\'Backtracking.exe\'" | '
        'Where-Object ExecutablePath -eq $env:BT_QUERY_TARGET | Select-Object '
        'ProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress'], env=env,text=True)
    return json.loads(result) if result.strip() else None

def scenario(label):
    inputs = check_inputs()
    home = root / label
    install = home / "install"
    install.mkdir(parents=True)
    target = install / "Backtracking.exe"
    fixture = root / ("old.exe" if label == "old-key" else "trusted.exe")
    shutil.copy2(fixture,target)
    original = snapshot(install)
    profile = home / "local"
    updates = profile / "Backtracking/Updates"
    txn = updates / ("txn-" + str(uuid.uuid4()))
    txn.mkdir(parents=True)
    save(updates / "policy.json", {"mode":"manual","skipped":None})
    error = home / "fixture-error.txt"
    env = dict(os.environ, LOCALAPPDATA=str(profile),BT_FIXTURE_ERROR_FILE=str(error))
    out = evidence / label
    out.mkdir()
    record = dict(inputs=inputs,before=original,target=str(target),fixture_version="0.2.2")
    parent_error = home / "parent-error.txt"
    parent = subprocess.Popen([target],env=dict(env,BT_FIXTURE_ERROR_FILE=str(parent_error)))
    helper = None
    boot = None
    try:
        time.sleep(4)
        assert not parent_error.exists(), parent_error.read_text(encoding="utf8")
        assert parent.poll() is None
        note = f"native transaction {txn.name}"
        request = dict(target=str(target),parent_pid=parent.pid,version="0.2.3",notes=note)
        save(txn / "request.json",request)
        for path,name in ((candidate,"download.exe"),(receipt,"manifest.json"),(signature,"manifest.sig"),(target,"helper.exe")):
            shutil.copy2(path,txn/name)
        if label == "wrong-signature":
            sig = bytearray((txn/"manifest.sig").read_bytes())
            sig[0] ^= 1
            (txn/"manifest.sig").write_bytes(sig)
        record["staged"] = snapshot(txn)
        assert record["staged"]["helper.exe"] == original["Backtracking.exe"]
        helper = subprocess.Popen([txn/"helper.exe","--backtracking-apply-update",txn], env=env)
        if label == "positive":
            until(lambda: (txn/"attached").exists(),15,"verified and attached")
            assert parent.poll() is None and not (txn/"healthy").exists()
            # The harness releases the real parent's process handle after the native attach handshake.
            parent.terminate()
            parent.wait(10)
            until(lambda: (txn/"committed").exists(),40,"native health commitment")
            assert helper.wait(15) == 0
            assert (txn/"healthy").read_bytes() == b"0.2.3" and (txn/"committed").read_bytes() == b""
            last = json.loads((updates/"last-update.json").read_bytes())
            assert last == {"version":"0.2.3","notes":note}
            boot = boot_process(target)
            assert boot and "--backtracking-updated" in boot["CommandLine"] and str(txn) in boot["CommandLine"]
            time.sleep(12)
            assert boot_process(target) == boot
            assert snapshot(install) == {"Backtracking.exe":inputs[candidate.name]} and not (txn/"download.exe").exists()
            for name in ("attached","healthy","committed"):
                shutil.copy2(txn/name,out/name)
            shutil.copy2(updates/"last-update.json",out)
            record.update(boot=boot,alive_seconds_after_commit=12,health="0.2.3",last_update=last)
        else:
            until(lambda: error.exists() and error.stat().st_size,20,"real helper rejection")
            message = error.read_text(encoding="utf8")
            assert message == "The release signature does not match the trusted key.", message
            assert parent.poll() is None and snapshot(install) == original
            assert not any((txn/n).exists() for n in ("attached","healthy","committed","recovered"))
            assert not (updates/"last-update.json").exists()
            record.update(error=message,parent_alive=True)
        record["passed"] = True
    finally:
        record["after"] = snapshot(install)
        record["signals"] = {name:(txn/name).exists() for name in ("attached","healthy","committed","recovered")}
        save(out/"result.json",record)
        if (txn/"request.json").exists():
            shutil.copy2(txn/"request.json",out)
        print(json.dumps(record),flush=True)
        for process in (helper,parent):
            if process and process.poll() is None:
                process.kill()
                process.wait(10)
        if boot:
            subprocess.run(["taskkill","/PID",str(boot["ProcessId"]),"/F"], check=False)

if sys.argv[1] == "build":
    build()
else:
    for case in ("wrong-signature","old-key","positive"):
        scenario(case)
