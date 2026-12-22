//! The scale a host wants an editor at, for `Editor::size()`.

use std::cell::Cell;

thread_local! {
    static HOST_SCALE: Cell<Option<f64>> = const { Cell::new(None) };
}

/// The scale the host asked for, while it measures the editor: 1.5 for 150%. Call inside
/// `Editor::size()`. A host measures an editor before that has a window whose display would tell.
/// `None` when the host named no scale.
pub fn host_scale_factor() -> Option<f64> {
    HOST_SCALE.get()
}

pub(crate) fn with_host_scale<T>(scale: Option<f64>, measure: impl FnOnce() -> T) -> T {
    struct Restore(Option<f64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOST_SCALE.set(self.0);
        }
    }
    let _restore = Restore(HOST_SCALE.replace(scale));
    measure()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scale_lasts_for_one_measurement() {
        assert_eq!(host_scale_factor(), None);
        with_host_scale(Some(1.5), || {
            assert_eq!(host_scale_factor(), Some(1.5));
            with_host_scale(None, || assert_eq!(host_scale_factor(), None));
            assert_eq!(host_scale_factor(), Some(1.5));
        });
        assert_eq!(host_scale_factor(), None);
    }
}
