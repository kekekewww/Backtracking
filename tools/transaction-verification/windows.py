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
import wave
import tempfile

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
            let report = serde_json::json!({
                "pid": std::process::id(),
                "role": if std::env::args().nth(1).as_deref() == Some("--backtracking-apply-update") { "helper" } else { "desktop" },
                "message": error.to_string()
            });
            let _ = std::fs::write(path, report.to_string());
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
        'ProcessId,ParentProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress'], env=env,text=True)
    return json.loads(result) if result.strip() else None

def seed_data(home, updates):
    token = str(uuid.uuid4())
    saved = home / "saved"
    output = home / "output"
    settings = updates.parent / "Settings"
    for directory in (saved, output, settings):
        directory.mkdir()
    keys = {"retain-silence":"1","always-on-top":"1","show-bar-lines":"1","wav-force-mono":"1",
            "history-seconds":"60","show-level-meters":"0","output-folder-cleanup-days":"7",
            "saved-snapshots-folder":str(saved),"output-folder":str(output)}
    paths = []
    for name, value in keys.items():
        path = settings / name
        path.write_text(value, encoding="utf8")
        paths.append(path)
    policy = updates / "policy.json"
    save(policy, {"mode":"automatic","skipped":None})
    marker = saved / "marker.txt"
    marker.write_text(token, encoding="utf8")
    paths.extend([policy,marker])
    for folder in (saved,output):
        path = folder / (token + ".wav")
        with wave.open(str(path),"wb") as audio:
            audio.setparams((1,2,8000,0,"NONE","not compressed"))
            audio.writeframes(uuid.UUID(token).bytes * 100)
        paths.append(path)
    return paths

def stage_negative(label, txn):
    sig = txn / "manifest.sig"
    if label == "wrong-signature":
        value = bytearray(sig.read_bytes())
        value[0] ^= 1
        sig.write_bytes(value)
    elif label == "zero":
        sig.write_bytes(bytes(64))
    elif label == "test-key":
        # Only an ephemeral test key; no production signing capability on this runner.
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            key = Path(tmp) / "test.pem"
            subprocess.run(["openssl","genpkey","-algorithm","ED25519","-out",key],check=True)
            subprocess.run(["openssl","pkeyutl","-sign","-rawin","-inkey",key,
                            "-in",txn/"manifest.json","-out",sig],check=True)
    elif label == "payload":
        path = txn / "download.exe"
        with path.open("r+b") as f:
            f.seek(-1,2)
            b = f.read(1)
            f.seek(-1,2)
            f.write(bytes([b[0] ^ 1]))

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
    data = seed_data(home,updates)
    def data_hashes():
        return {str(p.relative_to(home)):sha(p) for p in data}
    seeded = data_hashes()
    error = home / "fixture-error.txt"
    env = dict(os.environ, LOCALAPPDATA=str(profile),BT_FIXTURE_ERROR_FILE=str(error))
    out = evidence / label
    out.mkdir()
    record = dict(inputs=inputs,before=original,target=str(target),fixture_version="0.2.2", data={"seeded":seeded})
    parent_error = home / "parent-error.txt"
    parent = subprocess.Popen([target],env=dict(env,BT_FIXTURE_ERROR_FILE=str(parent_error)))
    helper = None
    boot = None
    try:
        time.sleep(4)
        assert not parent_error.exists(), parent_error.read_text(encoding="utf8")
        assert parent.poll() is None
        record["data"]["before-apply"] = data_hashes()
        assert record["data"]["before-apply"] == seeded
        note = f"native transaction {txn.name}"
        request = dict(target=str(target),parent_pid=parent.pid,version=("0.2.4" if label == "version" else "0.2.3"),notes=note)
        save(txn / "request.json",request)
        for path,name in ((candidate,"download.exe"),(receipt,"manifest.json"),(signature,"manifest.sig"),(target,"helper.exe")):
            shutil.copy2(path,txn/name)
        stage_negative(label,txn)
        record["staged"] = snapshot(txn)
        assert record["staged"]["helper.exe"] == original["Backtracking.exe"]
        helper = subprocess.Popen([txn/"helper.exe","--backtracking-apply-update",txn], env=env)
        if label == "no-health":
            until(lambda: (txn/"attached").is_file(),15,"native validation and attach")
            assert parent.poll() is None
            prior = boot_process(target)
            assert prior and prior["ProcessId"] == parent.pid
            # A directory at the receipt pathname makes create_new(file) fail. No binary or ACL changes.
            health = txn/"healthy"
            health.mkdir()
            parent.terminate()
            parent.wait(10)
            backup = install/(".backtracking-"+txn.name+".old")
            until(backup.is_file,10,"helper created rollback copy")
            launch = boot_process(target)
            assert launch and launch["ParentProcessId"] == helper.pid
            assert "--backtracking-updated" in launch["CommandLine"] and str(txn) in launch["CommandLine"]
            during = snapshot(install)
            assert during[target.name] == inputs[candidate.name] and during[backup.name] == original[target.name]
            assert health.is_dir() and not health.is_file() and not (txn/"committed").exists()
            assert helper.wait(35) == 0
            boot = boot_process(target)
            assert boot and boot["ParentProcessId"] == helper.pid and boot["ProcessId"] != launch["ProcessId"]
            assert "--backtracking-update-recovery" in boot["CommandLine"] and str(txn) in boot["CommandLine"]
            time.sleep(12)
            assert boot_process(target) == boot
            recovered = (txn/"recovered").read_text(encoding="utf8")
            assert "did not report a healthy startup" in recovered
            assert snapshot(install) == original and not (txn/"download.exe").exists()
            assert not (txn/"committed").exists() and not (updates/"last-update.json").exists()
            assert health.is_dir() and not list(health.iterdir())
            assert data_hashes() == seeded
            record["data"]["after-recovery"] = data_hashes()
            record.update(prior=prior,helper_pid=helper.pid,candidate_process=launch,
                          during_replacement=during,restarted_original=boot,recovered=recovered,
                          recovery_alive_seconds=12,versions=["0.2.2 fixture","0.2.3","0.2.2 fixture"],
                          injected_directory_before_cleanup=str(health),healthy_file=health.is_file(),
                          committed_file=False,last_update_file=False,
                          transaction_entries_before_cleanup=sorted(p.name for p in txn.iterdir()))
            shutil.copy2(txn/"recovered",out/"recovered.txt")
            # Remove only the empty fault-injection directory, after observing the real rollback.
            health.rmdir()
        elif label == "positive":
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
            record["data"]["after-commit"] = data_hashes()
            assert record["data"]["after-commit"] == seeded
            subprocess.run(["taskkill","/PID",str(boot["ProcessId"]),"/F"],check=True)
            boot = None
            record["restarts"] = []
            for i in range(2):
                with subprocess.Popen([target],env=env) as restarted:
                    try:
                        time.sleep(12)
                        assert restarted.poll() is None
                        live = boot_process(target)
                        assert live and live["ProcessId"] == restarted.pid
                        record["restarts"].append(live)
                        record["data"][f"restart-{i+1}"] = data_hashes()
                        assert data_hashes() == seeded and snapshot(install) == {"Backtracking.exe":inputs[candidate.name]}
                    finally:
                        if restarted.poll() is None:
                            restarted.terminate()
                        restarted.wait(10)
        else:
            until(lambda: error.exists() and error.stat().st_size,20,"real helper rejection")
            diagnostic = json.loads(error.read_text(encoding="utf8"))
            assert diagnostic["pid"] == helper.pid and diagnostic["role"] == "helper"
            assert not parent_error.exists()
            record.update(helper_diagnostic=diagnostic, helper_pid=helper.pid, parent_pid=parent.pid,
                          parent_error_present=parent_error.exists())
            message = diagnostic["message"]
            expected = {"version":"The manifest does not match the requested Windows update.",
                        "payload":"The update download failed its SHA-256 integrity check."}
            assert message == expected.get(label,"The release signature does not match the trusted key."), message
            assert parent.poll() is None and snapshot(install) == original
            assert not any((txn/n).exists() for n in ("attached","healthy","committed","recovered"))
            assert not (updates/"last-update.json").exists()
            record.update(error=message,parent_alive=True)
            assert snapshot(txn) == record["staged"]
            record["data"]["after-rejection"] = data_hashes()
            assert data_hashes() == seeded
        record["passed"] = True
    finally:
        record["after"] = snapshot(install)
        record["signals"] = {name:(txn/name).exists() for name in ("attached","healthy","committed","recovered")}
        record["transaction_after"] = snapshot(txn)
        record["install_residue"] = [p.name for p in install.iterdir() if p.suffix in (".old",".new")]
        assert not record["install_residue"]
        if helper is not None:
            forced = helper.poll() is None
            if forced:
                helper.terminate()
            record["helper_exit"] = helper.wait(10)
            record["helper_stopped_by_harness"] = forced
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
    for case in ("zero","wrong-signature","old-key","test-key","version","payload","positive","no-health"):
        scenario(case)
