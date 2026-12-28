//! Test support: gives the test process a clipboard of its own.

use std::ffi::c_void;
use std::ptr::null;
use std::sync::{Mutex, MutexGuard, OnceLock};

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowStationW(
        name: *const u16,
        flags: u32,
        access: u32,
        security: *const c_void,
    ) -> *mut c_void;
    fn SetProcessWindowStation(station: *mut c_void) -> i32;
    fn GetProcessWindowStation() -> *mut c_void;
    fn CreateDesktopW(
        name: *const u16,
        device: *const u16,
        mode: *const c_void,
        flags: u32,
        access: u32,
        security: *const c_void,
    ) -> *mut c_void;
}

/// Each window station has its own clipboard, so moving to a new one keeps the
/// tests away from the user's. Hold the guard while using the clipboard.
pub fn enter() -> MutexGuard<'static, ()> {
    static MOVED: OnceLock<()> = OnceLock::new();
    static IN_USE: Mutex<()> = Mutex::new(());
    MOVED.get_or_init(|| unsafe {
        let station = CreateWindowStationW(null(), 0, 0x37F, null());
        assert!(!station.is_null(), "can't create a window station");
        assert_ne!(SetProcessWindowStation(station), 0);
        assert_eq!(GetProcessWindowStation(), station);
        let name: Vec<u16> = "Default\0".encode_utf16().collect();
        let desktop = CreateDesktopW(name.as_ptr(), null(), null(), 0, 0x1FF, null());
        assert!(!desktop.is_null(), "can't create a desktop");
        // Windows reuses the station, so clear what an earlier run left in it.
        let _open = clipboard_win::Clipboard::new_attempts(20).unwrap();
        clipboard_win::raw::empty().unwrap();
    });
    IN_USE.lock().unwrap_or_else(|e| e.into_inner())
}
