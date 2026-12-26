//! When kairosd stops for an update, or the system asks it to quit at logout or shutdown, the recorder first writes the
//! part of the minute since its last `present`, which would be lost otherwise.

use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use kairos_core::{paths, update, wakatime};

use crate::diag::diag;
use crate::Msg;

const WAIT: Duration = Duration::from_secs(2);

static RECORDER: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();

pub fn init(tx: Sender<Msg>) {
    if RECORDER.set(Mutex::new(tx)).is_ok() {
        on_quit();
    }
}

/// Returns once the recorder has written it, or after two seconds.
pub fn flush() {
    ask(Msg::Stop);
}

/// Ends the process without what a normal exit still runs, which can wait for a thread that is stuck.
pub fn at_once(code: i32) -> ! {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: ends the process, nothing runs after it.
    unsafe {
        libc::_exit(code)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        #[cfg(windows)]
        // SAFETY: ends this process, whose own handle is always valid.
        unsafe {
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
        std::process::exit(code)
    }
}

/// macOS asked it to quit, at a logout (which another app can still cancel) or from Activity Monitor. AppKit would exit
/// with 0, and launchd only starts it again after any other code.
#[cfg(target_os = "macos")]
pub fn told_to_quit() {
    diag!("kairosd: macOS asked it to quit, stopping");
    flush();
    std::process::exit(crate::update::RESTART)
}

fn ask(msg: fn(Sender<()>) -> Msg) {
    let Some(tx) = RECORDER.get() else { return };
    let (ack, done) = mpsc::channel();
    let sent = tx.lock().is_ok_and(|tx| tx.send(msg(ack)).is_ok());
    if sent {
        let _ = done.recv_timeout(WAIT);
    }
}

/// Off until the next login or `kairos start`. Editor plugins get their own settings back until then, or their heartbeats
/// would wait on a Kairos that isn't there instead of reaching Hackatime.
pub fn quit(dir: &Path) -> ! {
    diag!("kairosd: quit from the tray");
    let _held = prepare_quit(dir);
    // 0 is what keeps systemd and launchd from starting it again.
    std::process::exit(0)
}

fn prepare_quit(dir: &Path) -> Option<fs::File> {
    if let Err(e) = fs::write(dir.join(paths::QUIT_MARKER), "") {
        diag!("kairosd: could not leave the quit marker: {e}");
    }
    if let Some(install_dir) = update::running_installed() {
        update::was_quit(&install_dir);
    }
    // It goes out with the next start's upload: quitting doesn't wait for the network.
    ask(Msg::Quit);
    wakatime::park_to_quit(dir).inspect_err(|e| diag!("kairosd: could not give back the WakaTime config: {e:#}")).ok()
}

/// SIGTERM, SIGINT and SIGHUP still end kairosd the way they did, by the same signal, once the minute is written. A
/// signal kairosd was started ignoring (nohup ignores SIGHUP) stays ignored.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn on_quit() {
    use std::sync::atomic::{AtomicI32, Ordering};

    let ignored = |s: libc::c_int| {
        // SAFETY: all zeroes is a valid sigaction, and a null action only reads the current one into old.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(s, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
        }
    };
    let signals: Vec<libc::c_int> = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP].into_iter().filter(|&s| !ignored(s)).collect();
    if signals.is_empty() {
        return;
    }
    static WAKE: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn caught(sig: libc::c_int) {
        let b = sig as u8;
        // SAFETY: write is async-signal-safe and WAKE holds the pipe's open write end.
        unsafe { libc::write(WAKE.load(Ordering::Relaxed), (&b as *const u8).cast(), 1) };
    }

    let mut fds = [0; 2];
    // SAFETY: fds has room for the two descriptors pipe writes.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        // SAFETY: fd is one of the pipe's. Programs kairosd starts don't get them.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    WAKE.store(fds[1], Ordering::Relaxed);
    let reader = fds[0];
    let caught_here = signals.clone();
    let started = thread::Builder::new().name("stop".into()).spawn(move || {
        let mut b = 0u8;
        let sig = loop {
            // SAFETY: reads one byte into b from the pipe's read end.
            match unsafe { libc::read(reader, (&mut b as *mut u8).cast(), 1) } {
                1 => break Some(libc::c_int::from(b)),
                -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
                _ => break None,
            }
        };
        if let Some(sig) = sig {
            diag!("kairosd: signal {sig}, stopping");
            flush();
        }
        for &s in &caught_here {
            // SAFETY: puts back the default action.
            unsafe { libc::signal(s, libc::SIG_DFL) };
        }
        if let Some(sig) = sig {
            // SAFETY: the signal kairosd was sent, now with its default action.
            unsafe { libc::raise(sig) };
        }
    });
    if started.is_ok() {
        for s in signals {
            // SAFETY: caught only writes one byte to the pipe.
            unsafe { libc::signal(s, caught as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        }
    }
}

/// Windows tells every top-level window the session is ending, and ends the process once they've all answered.
#[cfg(windows)]
fn on_quit() {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, TranslateMessage, MSG, WM_ENDSESSION,
        WNDCLASSW,
    };

    unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_ENDSESSION && w != 0 {
            flush();
        }
        // SAFETY: the arguments are the ones this window was sent.
        unsafe { DefWindowProcW(h, msg, w, l) }
    }

    let _ = thread::Builder::new().name("stop".into()).spawn(|| {
        let class: Vec<u16> = "kairosd-session\0".encode_utf16().collect();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), lpszClassName: class.as_ptr(), ..Default::default() };
        // SAFETY: wc and the class name outlive the window, which lives as long as this thread.
        let h = unsafe {
            if RegisterClassW(&wc) == 0 {
                return;
            }
            CreateWindowExW(0, class.as_ptr(), null(), 0, 0, 0, 0, 0, null_mut(), null_mut(), null_mut(), null())
        };
        if h.is_null() {
            return;
        }
        let mut msg = MSG::default();
        // SAFETY: msg is a valid MSG; a null window means this thread's queue.
        while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
            // SAFETY: msg came from GetMessageW.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn on_quit() {}

#[cfg(test)]
mod tests {
    use super::*;

    // The only test that may set RECORDER, which is for the whole process.
    #[test]
    fn quitting_leaves_the_marker_and_gives_plugins_their_settings_back() {
        let dir = std::env::temp_dir().join(format!("kairos-quit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join(".wakatime.cfg");
        let before = "[settings]\napi_url = https://hackatime.hackclub.com/api/hackatime/v1\napi_key = theirs\n";
        fs::write(&cfg, before).unwrap();
        wakatime::take(&dir, &cfg).unwrap();
        let (tx, rx) = mpsc::channel();
        let recorder = crate::recorder::Recorder::open(&dir, crate::status::shared(), false).unwrap();
        thread::spawn(move || recorder.run(crate::platform::Backends::NONE, rx));
        assert!(RECORDER.set(Mutex::new(tx)).is_ok());
        drop(prepare_quit(&dir));
        let log: String = kairos_core::event::log_files(&dir).iter().map(|f| fs::read_to_string(f).unwrap()).collect();
        kairos_core::event::verify_chain(log.lines(), Some(kairos_core::event::GENESIS)).unwrap();
        assert!(log.lines().last().unwrap().contains("\"kind\":\"quit\""), "written before kairosd exits: {log}");
        assert!(dir.join(paths::QUIT_MARKER).exists());
        assert_eq!(fs::read_to_string(&cfg).unwrap(), before);
        assert_eq!(wakatime::unpark(&dir).unwrap(), Some(cfg), "the next start takes it again");
        let _ = fs::remove_dir_all(&dir);
    }
}
