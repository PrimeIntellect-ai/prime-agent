use std::cell::Cell;

thread_local! {
    static FULLSCREEN_FALLBACK: Cell<bool> = const { Cell::new(false) };
}

pub fn with_fullscreen_image_fallback<T>(render: impl FnOnce() -> T) -> T {
    FULLSCREEN_FALLBACK.with(|flag| {
        let previous = flag.get();
        flag.set(true);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(render));
        flag.set(previous);
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

pub fn fullscreen_image_fallback_active() -> bool {
    FULLSCREEN_FALLBACK.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_restores_its_previous_state_even_across_a_panic() {
        assert!(!fullscreen_image_fallback_active());
        with_fullscreen_image_fallback(|| {
            assert!(fullscreen_image_fallback_active());
            std::panic::catch_unwind(|| {
                panic!("inner render fails");
            })
            .ok();
            assert!(fullscreen_image_fallback_active());
        });
        assert!(!fullscreen_image_fallback_active());
    }

    #[test]
    fn nested_guards_restore_the_outer_state() {
        with_fullscreen_image_fallback(|| {
            with_fullscreen_image_fallback(|| {
                assert!(fullscreen_image_fallback_active());
            });
            assert!(fullscreen_image_fallback_active());
        });
        assert!(!fullscreen_image_fallback_active());
    }
}
