use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command};
use std::ptr::null;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use backtracking_ui::text::{tr, tr_with};
use ed25519_dalek::VerifyingKey;
use semver::Version;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};

use crate::update_protocol::{MAX_ARTIFACT, MAX_MANIFEST, Manifest, Policy, stable_version};

use super::{Available, CURRENT, Download, POLICY, dialog, key};

const APPLY: &str = "--backtracking-apply-update";
const BOOT: &str = "--backtracking-updated";
const RECOVERY: &str = "--backtracking-update-recovery";
const LOCK_NAME: &str = "Local\\Backtracking.Desktop.Update.7c1311ad-1d75-4b4b-846a-ff7d0ef2dc79";
const ATTACH_TIMEOUT: Duration = Duration::from_secs(4);
const BOOT_TIMEOUT: Duration = Duration::from_secs(18);
const MAX_STATE: u64 = 128 * 1024;
const REQUEST: &str = "request.json";
const HEALTHY: &str = "healthy";
const COMMITTED: &str = "committed";
const HELPER: &str = "helper.exe";
const PACKAGE: &str = "download.exe";
const MANIFEST: &str = "manifest.json";
const SIGNATURE: &str = "manifest.sig";
/// Where an update that was downloaded while Backtracking ran waits for its next start.
const WAITING: &str = "waiting";
const ABOUT: &str = "update.json";
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
struct Request {
    target: PathBuf,
    parent_pid: u32,
    version: String,
    notes: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct LastUpdate {
    pub(super) version: String,
    pub(super) notes: String,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn directory() -> Result<PathBuf, String> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("Backtracking").join("Updates"))
        .ok_or_else(|| tr("Windows did not say where this user's application data is.").into())
}

pub(super) fn state<T: for<'a> Deserialize<'a>>(name: &str) -> Result<T, String> {
    let bytes = read_bounded(&directory()?.join(name), MAX_STATE)?;
    serde_json::from_slice(&bytes).map_err(display)
}

pub(super) fn last_update() -> Option<LastUpdate> {
    if let Some((false, _, request)) = boot_transaction() {
        return Some(LastUpdate {
            version: request.version,
            notes: request.notes,
        });
    }
    state("last-update.json").ok()
}

pub(super) fn save_state<T: Serialize>(name: &str, value: &T) -> Result<(), String> {
    let root = directory()?;
    fs::create_dir_all(&root).map_err(display)?;
    let data = serde_json::to_vec(value).map_err(display)?;
    let tmp = root.join(format!("state-{}-{}.tmp", process::id(), next()));
    write_new(&tmp, &data)?;
    let result = fs::rename(&tmp, root.join(name)).map_err(display);
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn mutex_name() -> Vec<u16> {
    wide(OsStr::new(LOCK_NAME))
}

fn next() -> u64 {
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(display)?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(display)?;
    if bytes.len() as u64 > limit {
        return Err(tr("The update file exceeds its size limit.").into());
    }
    Ok(bytes)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(display)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(display)
}

fn target_path() -> Result<PathBuf, String> {
    std::env::current_exe()
        .and_then(dunce::canonicalize)
        .map_err(display)
}

fn transaction(path: &Path) -> Result<PathBuf, String> {
    let root = dunce::canonicalize(directory()?).map_err(display)?;
    let dir = dunce::canonicalize(path).map_err(display)?;
    if dir.parent() == Some(root.as_path())
        && dir
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("txn-"))
    {
        return Ok(dir);
    }
    Err(tr("The update transaction directory is invalid.").into())
}

fn request(dir: &Path) -> Result<Request, String> {
    let bytes = read_bounded(&dir.join(REQUEST), MAX_STATE)?;
    serde_json::from_slice(&bytes).map_err(display)
}

fn lock(allow_existing: bool) -> Result<Handle, String> {
    let raw = unsafe { CreateMutexW(null(), 0, mutex_name().as_ptr()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error().to_string());
    }
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let handle = Handle(raw);
    if !allow_existing && already_exists {
        return Err(tr("Another Backtracking update is already running.").into());
    }
    Ok(handle)
}

fn active() -> bool {
    let raw = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, mutex_name().as_ptr()) };
    if raw.is_null() {
        return false;
    }
    drop(Handle(raw));
    true
}

fn launch_argument() -> Option<(std::ffi::OsString, PathBuf)> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next()?;
    let dir = args.next()?.into();
    if args.next().is_some() {
        return None;
    }
    Some((mode, dir))
}

fn boot_transaction() -> Option<(bool, PathBuf, Request)> {
    let (mode, dir) = launch_argument()?;
    if mode != BOOT && mode != RECOVERY {
        return None;
    }
    let dir = transaction(&dir).ok()?;
    let request = request(&dir).ok()?;
    if request.target != target_path().ok()? || (mode == BOOT && request.version != CURRENT) {
        return None;
    }
    Some((mode == RECOVERY, dir, request))
}

pub(super) fn suppress_check() -> bool {
    boot_transaction().is_some()
}

pub(super) fn other_launch_during_update() -> bool {
    active() && !suppress_check()
}

pub(super) fn helper_entry() -> Result<bool, String> {
    let Some((mode, dir)) = launch_argument() else {
        return Ok(false);
    };
    if mode != APPLY {
        return Ok(false);
    }
    let dir = transaction(&dir)?;
    if target_path()? != dir.join(HELPER) {
        return Err(tr("The update helper was not started from its transaction directory.").into());
    }
    apply(&dir)?;
    Ok(true)
}

fn new_transaction() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("txn-{}-{}-{}", process::id(), now.as_nanos(), next())
}

fn write_package(dir: &Path, download: &Download) -> Result<(), String> {
    write_new(&dir.join(PACKAGE), &download.bytes)?;
    write_new(&dir.join(MANIFEST), &download.update.manifest)?;
    write_new(&dir.join(SIGNATURE), &download.update.signature)
}

/// Keeps `download` for the next start, in place of an update that waits already.
pub(super) fn keep(download: &Download) -> Result<(), String> {
    keep_in(&directory()?.join(WAITING), download)
}

fn keep_in(dir: &Path, download: &Download) -> Result<(), String> {
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(display)?;
    }
    fs::create_dir_all(dir).map_err(display)?;
    write_package(dir, download)?;
    let about = LastUpdate {
        version: download.update.version.to_string(),
        notes: download.update.notes.clone(),
    };
    // Last, so that a package that was cut short has none.
    write_new(
        &dir.join(ABOUT),
        &serde_json::to_vec(&about).map_err(display)?,
    )
}

/// The update an earlier run kept, when it is whole, signed and newer than this version. It
/// leaves its place first, so one that cannot be installed is not tried at each start.
pub(super) fn take_waiting() -> Option<Download> {
    let root = directory().ok()?;
    let dir = root.join(new_transaction());
    fs::rename(root.join(WAITING), &dir).ok()?;
    let waiting = key()
        .zip(stable_version(CURRENT))
        .and_then(|(key, current)| read_waiting(&dir, &key, &current).ok());
    let _ = fs::remove_dir_all(&dir);
    waiting
}

fn read_waiting(dir: &Path, key: &VerifyingKey, current: &Version) -> Result<Download, String> {
    let about: LastUpdate =
        serde_json::from_slice(&read_bounded(&dir.join(ABOUT), MAX_STATE)?).map_err(display)?;
    let version = stable_version(&about.version)
        .filter(|version| version > current)
        .ok_or_else(|| tr("The update is not newer than this version."))?;
    let manifest = read_bounded(&dir.join(MANIFEST), MAX_MANIFEST as u64)?;
    let signature = read_bounded(&dir.join(SIGNATURE), 64)?;
    let verified = Manifest::verify(key, &manifest, &signature, &version)?;
    let bytes = read_bounded(&dir.join(PACKAGE), verified.size as u64)?;
    verified.verify_artifact(&bytes)?;
    Ok(Download {
        update: Available {
            version,
            notes: about.notes,
            manifest,
            signature,
            verified,
        },
        bytes,
    })
}

pub(super) fn schedule(download: Download) -> Result<(), String> {
    let _lock = lock(false)?;
    let target = target_path()?;
    let root = directory()?;
    fs::create_dir_all(&root).map_err(display)?;
    let dir = root.join(new_transaction());
    fs::create_dir(&dir).map_err(display)?;
    let result = (|| {
        write_package(&dir, &download)?;
        let update = download.update;
        let request = Request {
            target: target.clone(),
            parent_pid: process::id(),
            version: update.version.to_string(),
            notes: update.notes,
        };
        write_new(
            &dir.join(REQUEST),
            &serde_json::to_vec(&request).map_err(display)?,
        )?;
        fs::copy(target, dir.join(HELPER)).map_err(display)?;

        let mut helper = Command::new(dir.join(HELPER))
            .arg(APPLY)
            .arg(&dir)
            .spawn()
            .map_err(display)?;
        if wait_for(&mut helper, &dir.join("attached"), None, ATTACH_TIMEOUT)? {
            return Ok(());
        }
        let _ = helper.kill();
        let _ = helper.wait();
        Err(tr("The Backtracking update helper did not start.").into())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

fn wait_for(
    child: &mut Child,
    signal: &Path,
    expected: Option<&str>,
    timeout: Duration,
) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait().map_err(display)?.is_some() {
            return Ok(false);
        }
        if let Ok(value) = fs::read_to_string(signal)
            && expected.is_none_or(|value_required| value == value_required)
        {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(35));
    }
    Ok(false)
}

fn apply(dir: &Path) -> Result<(), String> {
    // The original process owns the first handle until this helper has attached.
    let _lock = lock(true)?;
    let request = request(dir)?;
    let version = stable_version(&request.version)
        .ok_or_else(|| tr("The version of the update is invalid."))?;
    if version
        <= stable_version(CURRENT)
            .ok_or_else(|| tr("The installed Backtracking version is invalid."))?
    {
        return Err(tr("The update is not newer than this version.").into());
    }
    let parent = parent_process(&request)?;
    let key = key().ok_or_else(|| tr("This build does not have a trusted update signing key."))?;
    let manifest = read_bounded(&dir.join(MANIFEST), MAX_MANIFEST as u64)?;
    let signature = read_bounded(&dir.join(SIGNATURE), 64)?;
    let manifest = Manifest::verify(&key, &manifest, &signature, &version)?;
    let bytes = read_bounded(&dir.join(PACKAGE), manifest.size as u64)?;
    manifest.verify_artifact(&bytes)?;
    write_new(&dir.join("attached"), b"")?;
    if unsafe { WaitForSingleObject(parent.0, 60_000) } != WAIT_OBJECT_0 {
        return Err(tr("Backtracking did not close in time for the update.").into());
    }

    let result = replace_and_launch(dir, &request, &bytes);
    let _ = fs::remove_file(dir.join(PACKAGE));
    match result {
        Ok(()) => {
            let _ = save_state(
                "last-update.json",
                &LastUpdate {
                    version: request.version,
                    notes: request.notes,
                },
            );
        }
        Err(error) => {
            let original = read_bounded(&dir.join(HELPER), MAX_ARTIFACT as u64)?;
            if read_bounded(&request.target, MAX_ARTIFACT as u64).as_ref() != Ok(&original) {
                return Err(error);
            }
            let info = format!("{}\n\n{error}", previous_started());
            write_new(&dir.join("recovered"), info.as_bytes())?;
            Command::new(&request.target)
                .arg(RECOVERY)
                .arg(dir)
                .spawn()
                .map_err(display)?;
        }
    }
    Ok(())
}

fn parent_process(request: &Request) -> Result<Handle, String> {
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            request.parent_pid,
        )
    };
    if raw.is_null() {
        return Err(io::Error::last_os_error().to_string());
    }
    let process = Handle(raw);
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.0, 0, path.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    use std::os::windows::ffi::OsStringExt;
    let path = std::ffi::OsString::from_wide(&path[..len as usize]);
    if dunce::canonicalize(path).map_err(display)? != request.target {
        return Err(
            tr("The update target does not match the running Backtracking executable.").into(),
        );
    }
    Ok(process)
}

fn replace(target: &Path, incoming: &Path, backup: Option<&Path>) -> io::Result<()> {
    let target = wide(target.as_os_str());
    let incoming = wide(incoming.as_os_str());
    let backup = backup.map(|path| wide(path.as_os_str()));
    let ok = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            incoming.as_ptr(),
            backup.as_ref().map_or(null(), |path| path.as_ptr()),
            0,
            null(),
            null(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn previous_started() -> &'static str {
    tr("The previous version was started again.")
}

fn rollback(target: &Path, backup: &Path) -> Result<(), String> {
    let result = if target.exists() {
        replace(target, backup, None)
    } else {
        fs::rename(backup, target)
    };
    result.map_err(|error| {
        tr_with(
            "Could not restore the previous version. Its backup is {place}.\n{error}",
            &[("place", &backup.display()), ("error", &error)],
        )
    })
}

fn replace_and_launch(dir: &Path, request: &Request, bytes: &[u8]) -> Result<(), String> {
    let target = &request.target;
    let parent = target
        .parent()
        .ok_or_else(|| tr("Backtracking has no installation folder."))?;
    let current = read_bounded(target, MAX_ARTIFACT as u64)?;
    if current != read_bounded(&dir.join(HELPER), MAX_ARTIFACT as u64)? {
        return Err(tr("Backtracking changed on disk while the update was prepared.").into());
    }
    let nonce = dir
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| tr("The update transaction directory is invalid."))?;
    let incoming = parent.join(format!(".backtracking-{nonce}.new"));
    let backup = parent.join(format!(".backtracking-{nonce}.old"));
    let replacement = (|| {
        write_new(&incoming, bytes)?;
        if let Err(error) = replace(target, &incoming, Some(&backup)) {
            if backup.is_file() {
                rollback(target, &backup)?;
            }
            return Err(error.to_string());
        }
        let health = Command::new(target)
            .arg(BOOT)
            .arg(dir)
            .spawn()
            .map_err(display)
            .and_then(|mut candidate| {
                let health = wait_for(
                    &mut candidate,
                    &dir.join(HEALTHY),
                    Some(&request.version),
                    BOOT_TIMEOUT,
                );
                if !matches!(health, Ok(true)) {
                    let _ = candidate.kill();
                    let _ = candidate.wait();
                }
                health
            });
        if matches!(health, Ok(true)) {
            if let Err(error) = write_new(&dir.join(COMMITTED), b"") {
                // The new executable was already confirmed healthy.
                eprintln!("Unable to record the update notification: {error}");
            }
            let _ = fs::remove_file(&backup);
            return Ok(());
        }
        rollback(target, &backup)?;
        Err(tr("The new version of Backtracking did not start properly.").into())
    })();
    let _ = fs::remove_file(incoming);
    replacement
}

pub(super) fn app_ready() {
    let Some((recovered, dir, request)) = boot_transaction() else {
        return;
    };
    if recovered {
        // Not again at each start. Choosing an update mode makes it try once more.
        let mut policy = state::<Policy>(POLICY).unwrap_or_default();
        policy.failed = Some(request.version);
        let _ = save_state(POLICY, &policy);
        let _ = thread::Builder::new()
            .name("update-notice".into())
            .spawn(move || {
                let message = fs::read_to_string(dir.join("recovered"))
                    .unwrap_or_else(|_| previous_started().into());
                dialog::recovered(&message);
            });
        return;
    }
    if write_new(&dir.join(HEALTHY), CURRENT.as_bytes()).is_err() {
        return;
    }
    let _ = thread::Builder::new()
        .name("update-notice".into())
        .spawn(move || {
            let deadline = Instant::now() + BOOT_TIMEOUT;
            while Instant::now() < deadline {
                if dir.join(COMMITTED).is_file() {
                    dialog::completed(&request.version, &request.notes);
                    return;
                }
                thread::sleep(Duration::from_millis(70));
            }
        });
}

pub(super) fn clean_old_transactions() {
    let Ok(root) = directory() else { return };
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("txn-")
            || !entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
        {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.elapsed().ok());
        if age.is_some_and(|age| age > Duration::from_secs(86_400)) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let path = std::env::temp_dir().join(format!(
                "backtracking-update-test-{}-{}-{}",
                process::id(),
                now.as_nanos(),
                next()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            for _ in 0..20 {
                if fs::remove_dir_all(&self.0).is_ok() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn a_kept_update_is_taken_at_the_next_start_only_when_it_is_whole_signed_and_newer() {
        use ed25519_dalek::{Signer, SigningKey};
        use sha2::{Digest, Sha256};

        let signing = SigningKey::from_bytes(&[0x5a; 32]);
        let mut bytes = vec![0u8; 128];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c] = 0x40;
        bytes[0x40..0x46].copy_from_slice(b"PE\0\0\x64\x86");
        let manifest = serde_json::to_vec(&serde_json::json!({
            "version": "0.3.0",
            "platform": crate::update_protocol::PLATFORM,
            "artifact": crate::update_protocol::ARTIFACT,
            "size": bytes.len(),
            "sha256": format!("{:x}", Sha256::digest(&bytes)),
        }))
        .unwrap();
        let signature = signing.sign(&manifest).to_bytes().to_vec();
        let key = signing.verifying_key();
        let version = Version::new(0, 3, 0);
        let download = Download {
            update: Available {
                version: version.clone(),
                notes: "What is new".into(),
                verified: Manifest::verify(&key, &manifest, &signature, &version).unwrap(),
                manifest,
                signature,
            },
            bytes: bytes.clone(),
        };
        let folder = TestDirectory::new();
        let dir = folder.0.join(WAITING);
        let installed = Version::new(0, 2, 2);
        let read = || read_waiting(&dir, &key, &installed);

        keep_in(&dir, &download).unwrap();
        let waiting = read().unwrap();
        assert_eq!(waiting.update.version, version);
        assert_eq!(waiting.update.notes, "What is new");
        assert_eq!(waiting.bytes, bytes);
        // The version that runs now, or a newer one, has no use for it.
        assert!(read_waiting(&dir, &key, &version).is_err());
        let other_key = SigningKey::from_bytes(&[0xa5; 32]).verifying_key();
        assert!(read_waiting(&dir, &other_key, &installed).is_err());

        // Another one takes the place of the first.
        keep_in(&dir, &download).unwrap();
        assert!(read().is_ok());
        fs::remove_file(dir.join(ABOUT)).unwrap();
        assert!(read().is_err(), "a download that was cut short");
        keep_in(&dir, &download).unwrap();
        bytes[127] ^= 1;
        fs::write(dir.join(PACKAGE), &bytes).unwrap();
        assert!(read().is_err(), "a package that was changed");
    }

    #[test]
    fn native_replace_keeps_an_independent_backup_until_commit() {
        let dir = TestDirectory::new();
        let target = dir.0.join("Backtracking.exe");
        let incoming = dir.0.join("incoming");
        let backup = dir.0.join("backup");
        fs::write(&target, b"original").unwrap();
        fs::write(&incoming, b"candidate").unwrap();
        replace(&target, &incoming, Some(&backup)).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"candidate");
        assert_eq!(fs::read(&backup).unwrap(), b"original");
        rollback(&target, &backup).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert!(!backup.exists());
    }

    #[test]
    fn failure_to_launch_candidate_restores_original_at_same_path() {
        let dir = TestDirectory::new();
        let target = dir.0.join("Backtracking.exe");
        let transaction = dir.0.join("txn-test");
        fs::create_dir(&transaction).unwrap();
        fs::write(&target, b"original").unwrap();
        fs::write(transaction.join(HELPER), b"original").unwrap();
        let request = Request {
            target: target.clone(),
            parent_pid: process::id(),
            version: "9.9.9".into(),
            notes: "test".into(),
        };
        assert!(replace_and_launch(&transaction, &request, b"invalid executable").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert!(!transaction.join(COMMITTED).exists());
        assert!(!dir.0.join(".backtracking-txn-test.old").exists());
    }

    #[test]
    fn healthy_native_candidate_commits_the_replacement() {
        let dir = TestDirectory::new();
        let target = dir.0.join("Backtracking.exe");
        let transaction = dir.0.join("txn-healthy");
        fs::create_dir(&transaction).unwrap();
        fs::write(&target, b"original").unwrap();
        fs::write(transaction.join(HELPER), b"original").unwrap();
        let source = dir.0.join("fixture.rs");
        fs::write(
            &source,
            r#"
fn main() {
    let mut args = std::env::args_os().skip(1);
    assert_eq!(args.next().unwrap(), "--backtracking-updated");
    let dir = std::path::PathBuf::from(args.next().unwrap());
    std::fs::write(dir.join("healthy"), b"9.9.9").unwrap();
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(3) {
        if dir.join("committed").is_file() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::process::exit(1);
}
"#,
        )
        .unwrap();
        let fixture = dir.0.join("candidate.exe");
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(
            Command::new(rustc)
                .arg(&source)
                .arg("-o")
                .arg(&fixture)
                .status()
                .unwrap()
                .success()
        );
        let candidate = fs::read(&fixture).unwrap();
        let request = Request {
            target: target.clone(),
            parent_pid: process::id(),
            version: "9.9.9".into(),
            notes: "test".into(),
        };
        replace_and_launch(&transaction, &request, &candidate).unwrap();
        assert_eq!(fs::read(&target).unwrap(), candidate);
        assert!(transaction.join(COMMITTED).is_file());
        assert!(!dir.0.join(".backtracking-txn-healthy.old").exists());
    }
}
