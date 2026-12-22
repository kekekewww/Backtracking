//! Runs an add-on's program, which ends when the host does, however that happens.
//!
//! Windows does it with a job object. macOS has none, so `bt-addon-guard` stands between the two.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use unix::{AddonProcess, random_token};
#[cfg(windows)]
pub(super) use windows::{AddonProcess, random_token};

#[cfg(test)]
mod tests {
    use super::random_token;

    /// Not a test by itself: the tests of the host run this program again as an add-on.
    #[test]
    fn helper_child() {
        if std::env::var_os("BACKTRACKING_PROCESS_UNIT_TEST_CHILD").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    }

    #[test]
    fn random_tokens_are_full_length_and_differ() {
        let first = random_token().unwrap();
        let second = random_token().unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }
}
