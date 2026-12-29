//! Pure-Rust raw console mode (disables line buffering & double echo) and ANSI VT
//! enablement for live interactive OS sessions inside OrdoVM MicroVMs.

#[cfg(windows)]
mod imp {
    use std::ffi::{CString, c_void};

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;

    const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
    const ENABLE_LINE_INPUT: u32 = 0x0002;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetConsoleMode(h_console_handle: *mut c_void, lp_mode: *mut u32) -> i32;
        fn SetConsoleMode(h_console_handle: *mut c_void, dw_mode: u32) -> i32;
        fn SetConsoleTitleA(lp_console_title: *const u8) -> i32;
    }

    pub struct RawConsoleGuard {
        stdin_handle: *mut c_void,
        orig_in_mode: Option<u32>,
        stdout_handle: *mut c_void,
        orig_out_mode: Option<u32>,
    }

    impl RawConsoleGuard {
        pub fn enter() -> Self {
            unsafe {
                let h_in = GetStdHandle(STD_INPUT_HANDLE);
                let mut in_mode: u32 = 0;
                let orig_in_mode = if !h_in.is_null() && GetConsoleMode(h_in, &mut in_mode) != 0 {
                    let raw = in_mode
                        & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
                    let _ = SetConsoleMode(h_in, raw);
                    Some(in_mode)
                } else {
                    None
                };

                let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
                let mut out_mode: u32 = 0;
                let orig_out_mode =
                    if !h_out.is_null() && GetConsoleMode(h_out, &mut out_mode) != 0 {
                        let _ = SetConsoleMode(
                            h_out,
                            out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                        );
                        Some(out_mode)
                    } else {
                        None
                    };

                Self {
                    stdin_handle: h_in,
                    orig_in_mode,
                    stdout_handle: h_out,
                    orig_out_mode,
                }
            }
        }
    }

    impl Drop for RawConsoleGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(m) = self.orig_in_mode {
                    let _ = SetConsoleMode(self.stdin_handle, m);
                }
                if let Some(m) = self.orig_out_mode {
                    let _ = SetConsoleMode(self.stdout_handle, m);
                }
            }
        }
    }

    pub fn set_console_title(title: &str) {
        if let Ok(c) = CString::new(title) {
            unsafe {
                let _ = SetConsoleTitleA(c.as_ptr().cast());
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct RawConsoleGuard;
    impl RawConsoleGuard {
        pub fn enter() -> Self {
            Self
        }
    }
    pub fn set_console_title(_title: &str) {}
}

pub use imp::{RawConsoleGuard, set_console_title};
