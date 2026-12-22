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
    use super::super::testing::{ADDON_SAID, TestDir};
    use super::*;
    use std::time::{Duration, Instant};

    /// Not a test by itself: the tests of the host run this program again as an add-on.
    #[test]
    fn helper_child() {
        if std::env::var_os("BACKTRACKING_PROCESS_UNIT_TEST_CHILD").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    /// Not a test by itself: an add-on that says something and ends.
    #[test]
    fn helper_addon() {
        if std::env::var_os("BACKTRACKING_ADDON_TOKEN").is_some() {
            println!("{}", ADDON_SAID[0]);
            eprintln!("{}", ADDON_SAID[1]);
            std::process::exit(7);
        }
    }

    #[test]
    fn an_addon_prints_into_the_file_it_is_given() {
        let dir = TestDir::new();
        let path = dir.0.join("printed");
        std::fs::write(&path, "Before\n").unwrap();
        let output = super::super::files::append_private(&path).unwrap();
        let program = std::env::current_exe().unwrap();
        for output in [None, Some(&output)] {
            let mut addon = AddonProcess::launch(
                &program,
                &crate::addons::testing::addon_arguments(),
                &dir.0,
                &[("BACKTRACKING_ADDON_TOKEN".into(), "1".into())],
                output,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let code = loop {
                if let Some(code) = addon.try_wait().unwrap() {
                    break code;
                }
                assert!(Instant::now() < deadline, "The add-on did not end");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(code, 7);
        }
        // The program that runs the tests prints lines of its own.
        let printed = std::fs::read_to_string(&path).unwrap();
        assert!(printed.starts_with("Before\n"), "{printed}");
        for said in ADDON_SAID {
            assert_eq!(printed.matches(said).count(), 1, "{printed}");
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
