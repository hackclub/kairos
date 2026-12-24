use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::Result;

/// The person at the keyboard. Typing into the harness's pty is invisible to the system, so while the person reads or
/// types, the pointer moves a pixel and back every half second, which the system counts as input the way it does a
/// person's.
#[derive(Clone)]
pub struct Person {
    on: bool,
    busy: Arc<AtomicBool>,
    log: Arc<Mutex<Log>>,
}

#[derive(Default)]
struct Log {
    inputs: Vec<f64>,
    busy: Vec<(f64, f64)>,
}

impl Person {
    /// Presses a key when asked, without waiting for the system to be idle first.
    pub fn here() -> Person {
        Person { on: true, busy: Arc::default(), log: Arc::default() }
    }

    /// Off (no window to work in), it never touches anything.
    pub fn new(on: bool) -> Result<Person> {
        let person = Person { on, busy: Arc::default(), log: Arc::default() };
        if on {
            ready()?;
            // The system's idle clock starts with the display (or the last run's typing), and kairosd counts someone as
            // there until 60 s after their last input. Wait only until the system clock is past that.
            wait_idle();
            let p = person.clone();
            thread::spawn(move || loop {
                if p.busy.load(Ordering::Relaxed) {
                    p.press();
                }
                thread::sleep(Duration::from_millis(500));
            });
        }
        Ok(person)
    }

    /// Reading or typing, as opposed to waiting on the agent with hands off.
    pub fn busy(&self, yes: bool) {
        if !self.on || self.busy.swap(yes, Ordering::Relaxed) == yes {
            return;
        }
        let now = crate::now();
        let mut log = self.log.lock().unwrap();
        if yes {
            log.busy.push((now, f64::MAX));
        } else if let Some(last) = log.busy.last_mut() {
            last.1 = now;
        }
        drop(log);
        if yes {
            self.press();
        }
    }

    /// One key press, or the like.
    pub fn press(&self) {
        if self.on && nudge().is_ok() {
            self.log.lock().unwrap().inputs.push(crate::now());
        }
    }

    /// Types into the window in front with the system's own key events, one key at a time.
    pub fn type_text(&self, text: &str) -> Result<()> {
        for c in text.chars() {
            keys(Key::Char(c))?;
            self.log.lock().unwrap().inputs.push(crate::now());
            thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    }

    pub fn enter(&self) -> Result<()> {
        keys(Key::Enter)?;
        self.log.lock().unwrap().inputs.push(crate::now());
        Ok(())
    }

    pub fn tab(&self) -> Result<()> {
        keys(Key::Tab)?;
        self.log.lock().unwrap().inputs.push(crate::now());
        Ok(())
    }

    pub fn down(&self) -> Result<()> {
        keys(Key::Down)?;
        self.log.lock().unwrap().inputs.push(crate::now());
        Ok(())
    }

    /// Puts the image on the system's clipboard and pastes it into the window in front.
    pub fn paste_image(&self, png: &Path) -> Result<()> {
        copy_image(png)?;
        keys(Key::Paste)?;
        self.log.lock().unwrap().inputs.push(crate::now());
        Ok(())
    }

    /// The system's folder panel takes Command-Shift-G for a field to type a path in (macOS).
    pub fn go_to_folder(&self) -> Result<()> {
        go_to_folder()?;
        self.log.lock().unwrap().inputs.push(crate::now());
        Ok(())
    }

    pub fn inputs(&self) -> Vec<f64> {
        self.log.lock().unwrap().inputs.clone()
    }

    pub fn busy_times(&self) -> Vec<(f64, f64)> {
        let now = crate::now();
        self.log.lock().unwrap().busy.iter().map(|&(a, b)| (a, b.min(now))).collect()
    }
}

/// Waits until the system reports over 60 s since the last input, falling back to a full 61 s sleep.
fn wait_idle() {
    const WANT: f64 = 61.5;
    let Some(mut idle) = idle_secs() else {
        thread::sleep(Duration::from_secs(61));
        return;
    };
    while idle < WANT {
        thread::sleep(Duration::from_secs_f64((WANT - idle).clamp(0.5, WANT)));
        let Some(next) = idle_secs() else {
            thread::sleep(Duration::from_secs(61));
            return;
        };
        idle = next;
    }
}

#[cfg(target_os = "linux")]
fn idle_secs() -> Option<f64> {
    let out = std::process::Command::new("xprintidle").output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok())
        .flatten()
        .map(|ms| ms / 1000.0)
        .filter(|s| s.is_finite() && *s >= 0.0)
}

#[cfg(target_os = "macos")]
fn idle_secs() -> Option<f64> {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    const HID_SYSTEM_STATE: i32 = 1;
    const ANY_INPUT: u32 = u32::MAX;
    let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT) };
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

#[cfg(windows)]
fn idle_secs() -> Option<f64> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    (unsafe { GetLastInputInfo(&mut info) } != 0).then(|| f64::from(unsafe { GetTickCount() }.wrapping_sub(info.dwTime)) / 1000.0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn idle_secs() -> Option<f64> {
    None
}

/// Whether the person can make input, without making any: kairosd counts the input made just before it starts.
#[cfg(target_os = "linux")]
fn ready() -> Result<()> {
    let ok = std::process::Command::new("xdotool").arg("getmouselocation").output().map_err(|e| anyhow::anyhow!("xdotool: {e}"))?.status.success();
    anyhow::ensure!(ok, "xdotool can't reach the display");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn ready() -> Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn nudge() -> Result<()> {
    let ok = std::process::Command::new("xdotool")
        .args(["mousemove_relative", "--", "1", "0", "mousemove_relative", "--", "-1", "0"])
        .status()
        .map_err(|e| anyhow::anyhow!("xdotool: {e}"))?
        .success();
    anyhow::ensure!(ok, "xdotool could not move the pointer");
    Ok(())
}

#[derive(Clone, Copy)]
enum Key {
    Char(char),
    Enter,
    Tab,
    Down,
    Paste,
}

fn copy_image(png: &Path) -> Result<()> {
    let file = png.display();
    let mut copy = if cfg!(windows) {
        let mut c = std::process::Command::new("powershell");
        let set = format!("Add-Type -AssemblyName System.Windows.Forms, System.Drawing; [System.Windows.Forms.Clipboard]::SetImage([System.Drawing.Image]::FromFile('{file}'))");
        c.args(["-NoProfile", "-STA", "-Command", &set]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("osascript");
        c.args(["-e", &format!("set the clipboard to (read (POSIX file \"{file}\") as «class PNGf»)")]);
        c
    } else {
        let mut c = std::process::Command::new("xclip");
        c.args(["-selection", "clipboard", "-t", "image/png", "-i"]).arg(png);
        c
    };
    // xclip stays to serve the clipboard, so it must not hold the lab's own output open.
    let null = std::process::Stdio::null;
    anyhow::ensure!(copy.stdin(null()).stdout(null()).stderr(null()).status()?.success(), "the image never got on the clipboard");
    Ok(())
}

#[cfg(target_os = "linux")]
fn keys(k: Key) -> Result<()> {
    let mut xdotool = std::process::Command::new("xdotool");
    match k {
        Key::Char(c) => xdotool.args(["type", "--delay", "0", "--"]).arg(c.to_string()),
        Key::Enter => xdotool.args(["key", "Return"]),
        Key::Tab => xdotool.args(["key", "Tab"]),
        Key::Down => xdotool.args(["key", "Down"]),
        Key::Paste => xdotool.args(["key", "ctrl+v"]),
    };
    anyhow::ensure!(xdotool.status().map_err(|e| anyhow::anyhow!("xdotool: {e}"))?.success(), "xdotool could not type");
    Ok(())
}

#[cfg(target_os = "macos")]
fn keys(k: Key) -> Result<()> {
    use std::ffi::c_void;
    use std::ptr::null;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreateKeyboardEvent(source: *const c_void, key: u16, down: bool) -> *mut c_void;
        fn CGEventKeyboardSetUnicodeString(event: *mut c_void, length: usize, text: *const u16);
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }
    const HID_TAP: u32 = 0;
    let mut units = [0u16; 2];
    let (code, text): (u16, &[u16]) = match k {
        Key::Char(c) => (0, c.encode_utf16(&mut units)),
        Key::Enter => (36, &[]),
        Key::Tab => (48, &[]),
        Key::Down => (125, &[]),
        Key::Paste => (9, &[]),
    };
    const COMMAND: u64 = 0x0010_0000;
    for down in [true, false] {
        unsafe {
            let e = CGEventCreateKeyboardEvent(null(), code, down);
            anyhow::ensure!(!e.is_null(), "CGEventCreateKeyboardEvent failed");
            // Command and Shift from go_to_folder stay on for new events, and every letter has the A key's code.
            CGEventSetFlags(e, if matches!(k, Key::Paste) { COMMAND } else { 0 });
            if !text.is_empty() {
                CGEventKeyboardSetUnicodeString(e, text.len(), text.as_ptr());
            }
            CGEventPost(HID_TAP, e);
            CFRelease(e);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn go_to_folder() -> Result<()> {
    use std::ffi::c_void;
    use std::ptr::null;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreateKeyboardEvent(source: *const c_void, key: u16, down: bool) -> *mut c_void;
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }
    // The G key, with Command and Shift held.
    const G: u16 = 5;
    const COMMAND_SHIFT: u64 = 0x0010_0000 | 0x0002_0000;
    for down in [true, false] {
        unsafe {
            let e = CGEventCreateKeyboardEvent(null(), G, down);
            anyhow::ensure!(!e.is_null(), "CGEventCreateKeyboardEvent failed");
            CGEventSetFlags(e, COMMAND_SHIFT);
            CGEventPost(0, e);
            CFRelease(e);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn go_to_folder() -> Result<()> {
    anyhow::bail!("only a Mac's folder panel has a Go to Folder")
}

#[cfg(windows)]
fn keys(k: Key) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VK_CONTROL, VK_DOWN, VK_RETURN, VK_TAB,
    };
    let key = |vk: u16, scan: u16, flags: u32| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let mut events = Vec::new();
    match k {
        Key::Char(c) => {
            let mut units = [0u16; 2];
            for &u in c.encode_utf16(&mut units).iter() {
                events.push(key(0, u, KEYEVENTF_UNICODE));
                events.push(key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
        }
        Key::Paste => {
            const V: u16 = 0x56;
            events.extend([key(VK_CONTROL, 0, 0), key(V, 0, 0), key(V, 0, KEYEVENTF_KEYUP), key(VK_CONTROL, 0, KEYEVENTF_KEYUP)]);
        }
        Key::Down => {
            events.push(key(VK_DOWN, 0, KEYEVENTF_EXTENDEDKEY));
            events.push(key(VK_DOWN, 0, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP));
        }
        Key::Enter | Key::Tab => {
            let vk = if matches!(k, Key::Enter) { VK_RETURN } else { VK_TAB };
            events.push(key(vk, 0, 0));
            events.push(key(vk, 0, KEYEVENTF_KEYUP));
        }
    }
    let sent = unsafe { SendInput(events.len() as u32, events.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    anyhow::ensure!(sent == events.len() as u32, "SendInput sent {sent} of {}", events.len());
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn keys(_k: Key) -> Result<()> {
    anyhow::bail!("the lab can't type on this system")
}

#[cfg(target_os = "macos")]
fn nudge() -> Result<()> {
    use std::ffi::c_void;
    use std::ptr::null;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
        fn CGEventCreateMouseEvent(source: *const c_void, kind: u32, at: CGPoint, button: u32) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }
    const MOUSE_MOVED: u32 = 5;
    const HID_TAP: u32 = 0;
    unsafe {
        let here = CGEventCreate(null());
        anyhow::ensure!(!here.is_null(), "CGEventCreate failed");
        let at = CGEventGetLocation(here);
        CFRelease(here);
        let moved = CGEventCreateMouseEvent(null(), MOUSE_MOVED, at, 0);
        anyhow::ensure!(!moved.is_null(), "CGEventCreateMouseEvent failed");
        CGEventPost(HID_TAP, moved);
        CFRelease(moved);
    }
    Ok(())
}

#[cfg(windows)]
fn nudge() -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT};
    let step = |dx: i32| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy: 0, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: 0 } },
    };
    let moves = [step(1), step(-1)];
    let sent = unsafe { SendInput(moves.len() as u32, moves.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    anyhow::ensure!(sent == moves.len() as u32, "SendInput sent {sent} of {}", moves.len());
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn nudge() -> Result<()> {
    anyhow::bail!("the lab can't make input on this system")
}
