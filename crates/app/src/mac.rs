//! What the window toolkit leaves out on macOS.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

type Handler = extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> i16;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AEInstallEventHandler(class: u32, id: u32, handler: Handler, context: *mut c_void, system: u8) -> i16;
    fn TransformProcessType(process: *const [u32; 2], to: u32) -> i32;
}

static OPENED: AtomicBool = AtomicBool::new(false);

extern "C" fn opened(_: *const c_void, _: *mut c_void, _: *mut c_void) -> i16 {
    OPENED.store(true, Ordering::Relaxed);
    0
}

/// Whether someone opened Kairos again. macOS starts no second one then but tells the one that runs, also when that is the
/// panel or a window from before an update. Call it only once the event loop runs, or the toolkit's handler comes after this.
pub fn opened_again() -> bool {
    static LISTEN: Once = Once::new();
    // SAFETY: the handler is a plain function that lives as long as the program.
    LISTEN.call_once(|| unsafe {
        AEInstallEventHandler(u32::from_be_bytes(*b"aevt"), u32::from_be_bytes(*b"rapp"), opened, std::ptr::null_mut(), 0);
    });
    OPENED.swap(false, Ordering::Relaxed)
}

/// Before there is a window, or the panel's icon shows in the Dock until there is one.
pub fn stay_off_the_dock() {
    const THIS_PROCESS: [u32; 2] = [0, 2];
    const UI_ELEMENT: u32 = 4;
    // SAFETY: only reads the two numbers.
    unsafe { TransformProcessType(&THIS_PROCESS, UI_ELEMENT) };
}
