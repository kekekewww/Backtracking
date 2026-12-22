//! What the macOS app gets from the C functions.

use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use backtracking_addon_host::{
    BtAddonHost, bt_addon_host_command, bt_addon_host_free, bt_addon_host_new,
    bt_addon_host_shutdown, bt_addon_host_snapshot, bt_addon_string_free,
};
use serde_json::{Value, json};

struct Host(*mut BtAddonHost);

impl Host {
    fn new(root: &Path) -> Self {
        let root = CString::new(root.to_str().unwrap()).unwrap();
        let host =
            unsafe { bt_addon_host_new(root.as_ptr(), c"0.2.1".as_ptr(), c"en".as_ptr(), 0) };
        assert!(!host.is_null());
        Self(host)
    }

    fn snapshot(&self) -> Value {
        read(unsafe { bt_addon_host_snapshot(self.0) })
    }

    fn command(&self, request: Value) -> Value {
        let request = CString::new(request.to_string()).unwrap();
        read(unsafe { bt_addon_host_command(self.0, request.as_ptr()) })
    }

    /// The snapshot once it is as `wanted`.
    fn wait(&self, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = self.snapshot();
            if wanted(&snapshot) {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "{snapshot}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        unsafe {
            bt_addon_host_shutdown(self.0, 2500);
            bt_addon_host_free(self.0);
        }
    }
}

fn read(text: *mut c_char) -> Value {
    let value = serde_json::from_slice(unsafe { CStr::from_ptr(text) }.to_bytes()).unwrap();
    unsafe { bt_addon_string_free(text) };
    value
}

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn every_reason_comes_with_its_parts_to_translate() {
    let name = format!("backtracking-addon-abi-{}", std::process::id());
    let root = Folder(std::env::temp_dir().join(name));
    std::fs::create_dir_all(root.0.join("addons/com.example.empty")).unwrap();

    let host = Host::new(&root.0);
    let snapshot = host.wait(|snapshot| snapshot["addons"][0].is_object());
    assert_eq!(snapshot["ready"], true);
    assert_eq!(snapshot["error"], Value::Null);
    assert_eq!(snapshot["error_parts"], Value::Null);
    let broken = &snapshot["addons"][0];
    assert_eq!(broken["state"], "broken_package");
    let parts = &broken["reason_parts"];
    assert_eq!(parts["text"], "Its addon.json cannot be read: {reason}");
    let detail = parts["values"]["reason"].as_str().unwrap();
    assert_eq!(
        broken["reason"],
        format!("Its addon.json cannot be read: {detail}")
    );

    let start = json!({"schema": 1, "op": "start", "id": "com.example.none"});
    let ticket = host.command(start)["ticket"].clone();
    host.wait(|snapshot| {
        let completed = snapshot["completed"].as_array().unwrap();
        completed.contains(&ticket)
    });
    assert_eq!(
        host.command(json!({"schema": 1, "op": "take_result", "ticket": ticket})),
        json!({
            "schema": 1,
            "ok": false,
            "code": "failed",
            "message": "The add-on is not installed",
            "message_parts": {"text": "The add-on is not installed"},
        })
    );

    // The folder belongs to the first host as long as that runs.
    let second = Host::new(&root.0);
    let snapshot = second.wait(|snapshot| snapshot["error"] != Value::Null);
    assert_eq!(
        snapshot["error_parts"]["text"],
        "Another Backtracking may be using the add-on folder ({reason})"
    );
    let refused = second.command(json!({"schema": 1, "op": "start", "id": "com.example.none"}));
    assert_eq!(refused["message_parts"], snapshot["error_parts"]);
}
