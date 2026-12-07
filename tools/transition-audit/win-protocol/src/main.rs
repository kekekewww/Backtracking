#![allow(dead_code)]
mod update_protocol;
use ed25519_dalek::VerifyingKey;
use update_protocol::{hex_array, stable_version, Manifest};

// args: <public key hex> <manifest> <signature> <expected version> <artifact>
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let key = VerifyingKey::from_bytes(&hex_array::<32>(&a[1]).expect("key hex")).expect("key");
    assert!(!key.is_weak());
    let json = std::fs::read(&a[2]).unwrap_or_default();
    let sig = std::fs::read(&a[3]).unwrap_or_default();
    let version = stable_version(&a[4]).expect("version");
    match Manifest::verify(&key, &json, &sig, &version) {
        Err(e) => println!("REJECT manifest: {e}"),
        Ok(m) => match m.verify_artifact(&std::fs::read(&a[5]).unwrap_or_default()) {
            Err(e) => println!("REJECT artifact: {e}"),
            Ok(()) => println!("ACCEPT version {} size {}", m.version, m.size),
        },
    }
}
