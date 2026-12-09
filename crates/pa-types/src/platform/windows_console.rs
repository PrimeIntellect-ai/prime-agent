#[cfg(windows)]
#[derive(Clone, Copy)]
struct OriginalConsole {
    output_mode: u32,
}

#[cfg(windows)]
static ORIGINAL: std::sync::OnceLock<OriginalConsole> = std::sync::OnceLock::new();

#[cfg(windows)]
mod winapi {
    // The Win32 header names stay verbatim: the pinned-constants wall mirrors them.
    #![allow(non_snake_case)]

    use std::ffi::c_void;

    const STD_OUTPUT_HANDLE: i32 = -11;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    type Handle = *mut c_void;

    extern "system" {
        fn GetStdHandle(which: i32) -> Handle;
        fn GetConsoleMode(handle: Handle, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: Handle, mode: u32) -> i32;
        #[cfg(test)]
        fn GetConsoleOutputCP() -> u32;
        #[cfg(test)]
        fn GetConsoleCP() -> u32;
    }

    pub(crate) fn stdout_handle() -> Handle {
        unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
    }

    pub(crate) fn output_mode(handle: Handle) -> Option<u32> {
        let mut mode = 0;
        let ok = unsafe { GetConsoleMode(handle, std::ptr::from_mut(&mut mode)) };
        (ok != 0).then_some(mode)
    }

    pub(crate) fn set_output_mode(handle: Handle, mode: u32) -> bool {
        unsafe { SetConsoleMode(handle, mode) != 0 }
    }

    #[cfg(test)]
    pub(crate) fn output_codepage() -> u32 {
        unsafe { GetConsoleOutputCP() }
    }

    #[cfg(test)]
    pub(crate) fn input_codepage() -> u32 {
        unsafe { GetConsoleCP() }
    }

    pub(crate) const fn enable_vt() -> u32 {
        ENABLE_VIRTUAL_TERMINAL_PROCESSING
    }
}

pub fn init() {
    #[cfg(windows)]
    {
        let handle = winapi::stdout_handle();
        let Some(original_mode) = winapi::output_mode(handle) else {
            return;
        };
        let _ = ORIGINAL.set(OriginalConsole {
            output_mode: original_mode,
        });
        let _ = winapi::set_output_mode(handle, original_mode | winapi::enable_vt());
    }
}

pub fn restore() {
    #[cfg(windows)]
    {
        let Some(original) = ORIGINAL.get() else {
            return;
        };
        let handle = winapi::stdout_handle();
        let Some(current) = winapi::output_mode(handle) else {
            return;
        };
        if current & winapi::enable_vt() != 0 && original.output_mode & winapi::enable_vt() == 0 {
            // Only the VT bit [`init`] added comes off: raw mode (an
            // input-handle state) and any other bit the exit funnel's own
            // restores own stay untouched.
            let _ = winapi::set_output_mode(handle, current & !winapi::enable_vt());
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    struct ConsoleRestoreOnPanic;
    impl Drop for ConsoleRestoreOnPanic {
        fn drop(&mut self) {
            restore();
        }
    }

    #[test]
    fn init_preserves_codepages_and_restores_vt() {
        let handle = winapi::stdout_handle();
        let Some(original_mode) = winapi::output_mode(handle) else {
            // codepages untouched - a CI `tee` or a piped run must never
            // flip the host console.
            let before = (winapi::output_codepage(), winapi::input_codepage());
            init();
            assert_eq!(
                (winapi::output_codepage(), winapi::input_codepage()),
                before,
                "a non-console stdout must not be prepared"
            );
            return;
        };
        let original_output_cp = winapi::output_codepage();
        let original_input_cp = winapi::input_codepage();

        let _console_restore = ConsoleRestoreOnPanic;

        init();
        assert_eq!(winapi::output_codepage(), original_output_cp);
        assert_eq!(winapi::input_codepage(), original_input_cp);
        let mode = winapi::output_mode(handle).expect("the console mode");
        assert_ne!(
            mode & winapi::enable_vt(),
            0,
            "the VT bit rides the output mode: {mode:#x}"
        );

        restore();
        assert_eq!(
            winapi::output_codepage(),
            original_output_cp,
            "the output codepage stays unchanged"
        );
        assert_eq!(
            winapi::input_codepage(),
            original_input_cp,
            "the input codepage stays unchanged"
        );
        let back = winapi::output_mode(handle).expect("the console mode");
        assert_eq!(
            back & winapi::enable_vt(),
            original_mode & winapi::enable_vt(),
            "the restore hands back the original mode's VT state"
        );
    }
}
