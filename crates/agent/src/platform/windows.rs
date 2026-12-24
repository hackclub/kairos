use std::collections::HashMap;
use std::ffi::{c_void, OsString};
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use kairos_core::exclude::Exclusions;
use windows_sys::core::BOOL;
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation, ProcessHandleInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, ERROR_SUCCESS, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    STATUS_INFO_LENGTH_MISMATCH,
};
use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFamilyName;
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessId, GetProcessIoCounters, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, IO_COUNTERS,
    PROCESS_DUP_HANDLE, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FindWindowExW, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, GW_OWNER,
};

use crate::classify::{
    classify_with, is_agent_title, is_console_host, normalize, prompt_folder, terminal_window, titles_matter, Classified, Procs, Tree,
    CONSOLE_WINDOW,
};
use crate::diag::diag;
use crate::platform::tabs::{ActiveTabs, Tab};
use crate::platform::{Backends, Foreground, InputWatch, Sinks};
use crate::{now, Msg};

const POLL: Duration = Duration::from_secs(1);
const IDLE_MS: u32 = 60_000;
const WSL_SETTLED_MS: f64 = 5000.0;
const PSEUDO_CONSOLE: &str = "PseudoConsoleWindow";
// ConEmu's window, and the view of each tab inside it.
const CONEMU_WINDOW: &str = "VirtualConsoleClass";
const MAX_SESSIONS: usize = 512;
// ProcessConsoleHostProcess: the pid of the process's console host, with flags in the low two bits.
const CONSOLE_HOST_PROCESS: i32 = 49;

// 64-bit layout of PEB.ProcessParameters and RTL_USER_PROCESS_PARAMETERS fields.
#[cfg(target_pointer_width = "64")]
const PEB_PARAMS: usize = 0x20;
#[cfg(target_pointer_width = "64")]
const CURRENT_DIR: usize = 0x38;
#[cfg(target_pointer_width = "64")]
const COMMAND_LINE: usize = 0x70;
#[cfg(target_pointer_width = "64")]
const ENVIRONMENT: usize = 0x80;
#[cfg(target_pointer_width = "64")]
const ENVIRONMENT_SIZE: usize = 0x3F0;
#[cfg(target_pointer_width = "32")]
const PEB_PARAMS: usize = 0x10;
#[cfg(target_pointer_width = "32")]
const CURRENT_DIR: usize = 0x24;
#[cfg(target_pointer_width = "32")]
const COMMAND_LINE: usize = 0x40;
#[cfg(target_pointer_width = "32")]
const ENVIRONMENT: usize = 0x48;
#[cfg(target_pointer_width = "32")]
const ENVIRONMENT_SIZE: usize = 0x290;
// UNICODE_STRING is { u16 Length, u16 MaximumLength, PWSTR Buffer } and the pointer is aligned.
const USTR_BUFFER: usize = size_of::<usize>();
const MAX_ENV_BYTES: usize = 131_072;

struct Handle(HANDLE);

impl Handle {
    fn open(pid: u32, access: u32) -> Option<Handle> {
        let h = unsafe { OpenProcess(access, 0, pid) };
        (!h.is_null()).then(|| Handle(h))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn read_bytes(h: &Handle, addr: usize, out: &mut [u8]) -> bool {
    let mut read = 0usize;
    let ok = unsafe { ReadProcessMemory(h.0, addr as *const c_void, out.as_mut_ptr().cast(), out.len(), &mut read) };
    ok != 0 && read == out.len()
}

fn read_usize(h: &Handle, addr: usize) -> Option<usize> {
    let mut b = [0u8; size_of::<usize>()];
    read_bytes(h, addr, &mut b).then(|| usize::from_ne_bytes(b))
}

fn peb_params(pid: u32) -> Option<(Handle, usize)> {
    let h = Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ)?;
    // PROCESS_BASIC_INFORMATION is six pointer-sized slots, PebBaseAddress is the second.
    let mut info = [0usize; 6];
    let status = unsafe {
        NtQueryInformationProcess(h.0, ProcessBasicInformation, info.as_mut_ptr().cast(), size_of_val(&info) as u32, null_mut())
    };
    if status < 0 || info[1] == 0 {
        return None;
    }
    let params = read_usize(&h, info[1] + PEB_PARAMS).filter(|p| *p != 0)?;
    Some((h, params))
}

fn process_string(pid: u32, field: usize) -> Option<String> {
    let (h, params) = peb_params(pid)?;
    let mut head = [0u8; 2 * size_of::<usize>()];
    if !read_bytes(&h, params + field, &mut head) {
        return None;
    }
    let len = u16::from_ne_bytes([head[0], head[1]]) as usize;
    let buf = usize::from_ne_bytes(head[USTR_BUFFER..].try_into().ok()?);
    if len == 0 || len % 2 != 0 || buf == 0 {
        return None;
    }
    let mut bytes = vec![0u8; len];
    if !read_bytes(&h, buf, &mut bytes) {
        return None;
    }
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_ne_bytes([c[0], c[1]])).collect();
    Some(String::from_utf16_lossy(&wide))
}

// Reading an elevated process's memory is refused, asking for its command line isn't.
fn queried_command_line(pid: u32) -> Option<String> {
    let h = Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    // A UNICODE_STRING, then the text it points to.
    let mut buf = vec![0usize; 0x1_0010 / size_of::<usize>()];
    let size = size_of_val(&buf[..]);
    let status =
        unsafe { NtQueryInformationProcess(h.0, ProcessCommandLineInformation, buf.as_mut_ptr().cast(), size as u32, null_mut()) };
    if status < 0 {
        return None;
    }
    let len = buf[0] & 0xFFFF;
    let at = buf[1].checked_sub(buf.as_ptr() as usize)?;
    if len == 0 || at + len > size {
        return None;
    }
    let bytes: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).skip(at).take(len).collect();
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_ne_bytes([c[0], c[1]])).collect();
    Some(String::from_utf16_lossy(&wide))
}

fn command_line(pid: u32) -> Vec<String> {
    process_string(pid, COMMAND_LINE).or_else(|| queried_command_line(pid)).map(|l| split_command_line(&l)).unwrap_or_default()
}

fn process_env_var(pid: u32, key: &str) -> Option<String> {
    let (h, params) = peb_params(pid)?;
    let env_ptr = read_usize(&h, params + ENVIRONMENT).filter(|&p| p != 0)?;
    let len = (read_usize(&h, params + ENVIRONMENT_SIZE).unwrap_or(0).min(MAX_ENV_BYTES)) & !1;
    if len < 2 {
        return None;
    }
    let mut bytes = vec![0u8; len];
    if !read_bytes(&h, env_ptr, &mut bytes) {
        return None;
    }
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_ne_bytes([c[0], c[1]])).collect();
    let block = String::from_utf16_lossy(&wide);
    for entry in block.split('\0') {
        if entry.is_empty() {
            break;
        }
        if let Some((k, v)) = entry.split_once('=') {
            if k.eq_ignore_ascii_case(key) && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn process_created_ms(pid: u32) -> Option<i64> {
    let h = Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let (mut create, mut exit, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    if unsafe { GetProcessTimes(h.0, &mut create, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks = (u64::from(create.dwHighDateTime) << 32) | u64::from(create.dwLowDateTime);
    const EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    ticks.checked_sub(EPOCH_TICKS).map(|t| (t / 10_000) as i64)
}

fn split_command_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut started = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(cur);
    }
    args
}

#[derive(Default)]
struct Snapshot {
    tree: Tree,
    names: HashMap<u32, String>,
}

impl Snapshot {
    fn refresh(&mut self) {
        self.tree.clear();
        self.names.clear();
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let snap = Handle(snap);
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = unsafe { Process32FirstW(snap.0, &mut entry) };
        while ok != 0 {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            self.names.insert(entry.th32ProcessID, normalize(&String::from_utf16_lossy(&entry.szExeFile[..len])));
            self.tree.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            ok = unsafe { Process32NextW(snap.0, &mut entry) };
        }
    }

    fn session(&self, root: u32) -> Vec<u32> {
        if is_console_host(&self.name(root)) {
            console_clients(root)
        } else {
            vec![root]
        }
    }
}

/// A ConPTY session (a terminal tab or pane). Its console host keeps a hidden PseudoConsoleWindow
/// that the terminal makes the owner of its own window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pseudo {
    hwnd: usize,
    window: usize,
    /// The process Windows names for the session's window: the session's first shell when the
    /// terminal started it, or the console host for a console handed to the terminal.
    root: u32,
}

fn pseudo_consoles() -> Vec<Pseudo> {
    let class: Vec<u16> = PSEUDO_CONSOLE.encode_utf16().chain([0]).collect();
    let mut out = Vec::new();
    let mut hwnd = null_mut();
    for _ in 0..MAX_SESSIONS {
        hwnd = unsafe { FindWindowExW(null_mut(), hwnd, class.as_ptr(), null()) };
        if hwnd.is_null() {
            break;
        }
        let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
        if let (false, Some(root)) = (owner.is_null(), window_pid(hwnd)) {
            out.push(Pseudo { hwnd: hwnd as usize, window: owner as usize, root });
        }
    }
    out
}

fn console_host(root: u32) -> Option<Handle> {
    let h = Handle::open(root, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut info = 0usize;
    let status = unsafe {
        NtQueryInformationProcess(h.0, CONSOLE_HOST_PROCESS, (&mut info as *mut usize).cast(), size_of::<usize>() as u32, null_mut())
    };
    if status < 0 {
        return None;
    }
    match (info & !3) as u32 {
        0 => image_path(&h)
            .and_then(|p| p.file_name().map(|n| normalize(&n.to_string_lossy())))
            .is_some_and(|n| is_console_host(&n))
            .then_some(h),
        host if host == root => Some(h),
        host => Handle::open(host, PROCESS_QUERY_LIMITED_INFORMATION),
    }
}

fn image_path(h: &Handle) -> Option<PathBuf> {
    let mut buf = [0u16; 2048];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

fn exe_name(pid: u32) -> String {
    Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
        .and_then(|h| image_path(&h))
        .and_then(|p| p.file_name().map(|n| normalize(&n.to_string_lossy())))
        .unwrap_or_default()
}

fn reads(host: &Handle) -> Option<u64> {
    let mut io = IO_COUNTERS::default();
    (unsafe { GetProcessIoCounters(host.0, &mut io) } != 0).then_some(io.ReadOperationCount)
}

#[derive(Default)]
struct Sessions {
    hosts: HashMap<usize, (u32, Option<Handle>)>,
    active: ActiveTabs,
}

impl Sessions {
    fn poll(&mut self, consoles: &[Pseudo]) {
        self.hosts.retain(|hwnd, (root, _)| consoles.iter().any(|c| c.hwnd == *hwnd && c.root == *root));
        let tabs: Vec<Tab> = consoles
            .iter()
            .map(|c| {
                let (_, host) = self.hosts.entry(c.hwnd).or_insert((c.root, None));
                if host.is_none() {
                    *host = console_host(c.root);
                }
                Tab { id: c.hwnd, window: c.window, reads: host.as_ref().and_then(reads) }
            })
            .collect();
        self.active.update(&tabs);
    }

    fn shown(&self, consoles: &[Pseudo], window: usize) -> Vec<u32> {
        let active = self.active.of(window);
        let mut roots: Vec<u32> = consoles
            .iter()
            .filter(|c| c.window == window && active.is_none_or(|a| a.contains(&c.hwnd)))
            .map(|c| c.root)
            .collect();
        roots.sort_unstable();
        roots.dedup();
        roots
    }
}

fn window_pid(hwnd: HWND) -> Option<u32> {
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    (pid != 0).then_some(pid)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HandleEntry {
    value: HANDLE,
    _handle_count: usize,
    _pointer_count: usize,
    _granted_access: u32,
    object_type: u32,
    _attributes: u32,
    _reserved: u32,
}

fn handle_table(process: HANDLE) -> Vec<HandleEntry> {
    // PROCESS_HANDLE_SNAPSHOT_INFORMATION: a count and a reserved slot, then the entries.
    const HEADER: usize = 2;
    let mut buf = vec![0usize; 4096];
    for _ in 0..4 {
        let len = (buf.len() * size_of::<usize>()) as u32;
        let mut needed = 0u32;
        let status =
            unsafe { NtQueryInformationProcess(process, ProcessHandleInformation, buf.as_mut_ptr().cast(), len, &mut needed) };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            buf = vec![0; (needed as usize / size_of::<usize>()).max(buf.len()) * 2];
            continue;
        }
        if status < 0 {
            break;
        }
        let fits = (buf.len() - HEADER) * size_of::<usize>() / size_of::<HandleEntry>();
        let entries = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(HEADER).cast::<HandleEntry>(), buf[0].min(fits)) };
        return entries.to_vec();
    }
    Vec::new()
}

fn process_object_type() -> Option<u32> {
    static TYPE: OnceLock<Option<u32>> = OnceLock::new();
    *TYPE.get_or_init(|| {
        let me = Handle::open(std::process::id(), PROCESS_QUERY_LIMITED_INFORMATION)?;
        handle_table(unsafe { GetCurrentProcess() }).iter().find(|e| e.value == me.0).map(|e| e.object_type)
    })
}

fn console_clients(host: u32) -> Vec<u32> {
    let (Some(process_type), Some(h)) = (process_object_type(), Handle::open(host, PROCESS_QUERY_INFORMATION | PROCESS_DUP_HANDLE))
    else {
        return Vec::new();
    };
    let me = unsafe { GetCurrentProcess() };
    let mut clients = Vec::new();
    for entry in handle_table(h.0).iter().filter(|e| e.object_type == process_type) {
        let mut dup = null_mut();
        if unsafe { DuplicateHandle(h.0, entry.value, me, &mut dup, PROCESS_QUERY_LIMITED_INFORMATION, 0, 0) } == 0 {
            continue;
        }
        let dup = Handle(dup);
        let pid = unsafe { GetProcessId(dup.0) };
        if pid != 0 && pid != host && !clients.contains(&pid) {
            clients.push(pid);
        }
    }
    clients
}

impl Procs for Snapshot {
    const TITLE_HINTS: bool = true;

    fn tree(&self) -> &Tree {
        &self.tree
    }

    fn name(&self, pid: u32) -> String {
        self.names.get(&pid).cloned().unwrap_or_default()
    }

    fn exe(&self, pid: u32) -> Option<PathBuf> {
        image_path(&Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?)
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        process_string(pid, CURRENT_DIR).map(PathBuf::from)
    }

    fn cmdline(&self, pid: u32) -> Vec<String> {
        command_line(pid)
    }

    fn local_port(&self, pid: u32) -> Option<u16> {
        crate::ports::connected_port(pid)
    }

    fn env_var(&self, pid: u32, name: &str) -> Option<String> {
        process_env_var(pid, name)
    }

    fn env_readable(&self, pid: u32) -> bool {
        peb_params(pid).is_some()
    }

    fn created_ms(&self, pid: u32) -> Option<i64> {
        process_created_ms(pid)
    }
}

// The family name of a packaged (Store or MSIX) app, like `OpenAI.Codex_2p2nqsd0c76g0`.
fn package_family(pid: u32) -> Option<String> {
    let h = Handle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut name = [0u16; 128];
    let mut len = name.len() as u32;
    let ok = unsafe { GetPackageFamilyName(h.0, &mut len, name.as_mut_ptr()) } == ERROR_SUCCESS;
    ok.then(|| String::from_utf16_lossy(&name[..(len as usize).saturating_sub(1).min(name.len())]))
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// The console processes of the tab ConEmu shows (of each pane, when it's split). Each tab has a real console with a
/// hidden window, and its view keeps that window's handle in its first window long (WindowLongDCWnd_ConWnd in ConEmu's
/// Common.h). Only the views on screen are visible.
fn conemu_sessions(window: HWND) -> Vec<u32> {
    unsafe extern "system" fn add(view: HWND, out: LPARAM) -> BOOL {
        let out = unsafe { &mut *(out as *mut Vec<u32>) };
        if unsafe { IsWindowVisible(view) } != 0 && class_name(view) == CONEMU_WINDOW {
            // Handles fit in 32 bits, and a 32-bit ConEmu has no room for more.
            let console = unsafe { GetWindowLongW(view, 0) } as isize as HWND;
            out.extend(window_pid(console));
        }
        1
    }
    let mut out: Vec<u32> = Vec::new();
    unsafe { EnumChildWindows(window, Some(add), &mut out as *mut Vec<u32> as LPARAM) };
    out.sort_unstable();
    out.dedup();
    out
}

// Win32 class names don't name apps (every Electron app is Chrome_WidgetWin_1), so only the console
// class is passed on: the owner Windows reports for a console window is the shell inside it. A packaged app
// passes its family name instead, which tells apart apps whose programs share a name (the Codex app and ChatGPT
// both run ChatGPT.exe).
fn foreground(buf: &mut [u16], sessions: &Sessions, consoles: &[Pseudo]) -> Option<(usize, Foreground)> {
    let hwnd = unsafe { GetForegroundWindow() };
    let pid = window_pid(hwnd)?;
    let class = class_name(hwnd);
    let wclass = if class == CONSOLE_WINDOW { CONSOLE_WINDOW.to_string() } else { package_family(pid).unwrap_or_default() };
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
    let title = String::from_utf16_lossy(&buf[..n]);
    let sessions = if class == CONEMU_WINDOW { conemu_sessions(hwnd) } else { sessions.shown(consoles, hwnd as usize) };
    Some((hwnd as usize, Foreground { pid, wclass, title, sessions, window: hwnd as usize as u64 }))
}

pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    process_string(pid, CURRENT_DIR).map(PathBuf::from)
}

pub fn classify(fg: &Foreground, ex: &Exclusions) -> Classified {
    let mut snap = Snapshot::default();
    snap.refresh();
    let terminal = terminal_window(&snap, fg.pid, &fg.wclass);
    if !fg.sessions.is_empty() {
        let shown: Vec<u32> = fg.sessions.iter().flat_map(|&root| snap.session(root)).collect();
        snap.tree.show(fg.pid, &shown);
    }
    classify_with(&snap, fg.pid, &fg.wclass, &fg.title, terminal, ex)
}

pub fn godot_holds(dir: &Path) -> bool {
    let mut snap = Snapshot::default();
    snap.refresh();
    crate::classify::godot_holds(&snap, dir)
}

pub fn spawn(sinks: Sinks) -> Backends {
    thread::spawn(move || focus(sinks.foreground));
    let idle = if spawn_idle(sinks.events) { "GetLastInputInfo" } else { "none" };
    Backends { focus: "GetForegroundWindow", idle, ..Backends::NONE }
}

type FocusKey = (usize, u32, bool, Option<(String, String)>, Option<String>, Vec<u32>);

// A WSL shell's folder is only in its title, so a cd there changes nothing else. Browsers, editors and agent apps like
// T3 Code (every project in one window) name their tab or project there too, the same as on Linux.
fn focus_key(hwnd: usize, f: &Foreground, exe: &str) -> FocusKey {
    let folder = prompt_folder(&f.title).map(|(host, path)| (host.to_owned(), path));
    let track_title = f.wclass != CONSOLE_WINDOW && titles_matter(exe, &f.wclass.to_lowercase());
    let title = track_title.then(|| f.title.clone());
    (hwnd, f.pid, is_agent_title(&f.title), folder, title, f.sessions.clone())
}

fn focus(out: Sender<Option<Foreground>>) {
    let mut buf = [0u16; 512];
    let mut sessions = Sessions::default();
    let mut seen = None;
    let mut cached_exe: Option<(u32, String)> = None;
    loop {
        let consoles = pseudo_consoles();
        sessions.poll(&consoles);
        let fg = foreground(&mut buf, &sessions, &consoles);
        let key = fg.as_ref().map(|(hwnd, f)| {
            let exe = match &cached_exe {
                Some((pid, name)) if *pid == f.pid => name.as_str(),
                _ => {
                    cached_exe = Some((f.pid, exe_name(f.pid)));
                    cached_exe.as_ref().map_or("", |(_, name)| name.as_str())
                }
            };
            focus_key(*hwnd, f, exe)
        });
        if key != seen {
            seen = key;
            if out.send(fg.map(|(_, f)| f)).is_err() {
                return;
            }
        }
        thread::sleep(POLL);
    }
}

pub(crate) fn idle_ms() -> Option<u32> {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    (unsafe { GetLastInputInfo(&mut info) } != 0).then(|| unsafe { GetTickCount() }.wrapping_sub(info.dwTime))
}

fn spawn_idle(tx: Sender<Msg>) -> bool {
    if idle_ms().is_none() {
        diag!("kairosd: warning: presence unknown, emitting no present events (GetLastInputInfo failed)");
        return false;
    }
    thread::spawn(move || {
        let _ = tx.send(Msg::PresenceReady);
        let _ = tx.send(Msg::InputReady);
        let mut idle = false;
        let mut input = InputWatch::default();
        loop {
            thread::sleep(InputWatch::poll_every(idle));
            let Some(ms) = idle_ms() else { continue };
            if input.observe(now(), f64::from(ms) / 1000.0).is_some_and(|t| tx.send(Msg::Input(t)).is_err()) {
                return;
            }
            let now_idle = ms >= IDLE_MS;
            if now_idle != idle {
                idle = now_idle;
                if tx.send(if idle { Msg::Idled } else { Msg::Resumed }).is_err() {
                    return;
                }
            }
        }
    });
    true
}

/// The wsl.exe and wslhost.exe processes, without the ones kairosd started.
pub fn wsl_processes() -> Vec<crate::wsl::Process> {
    let mut snap = Snapshot::default();
    snap.refresh();
    let me = std::process::id();
    let mut out = Vec::new();
    for (&pid, name) in &snap.names {
        let host = name == "wslhost";
        if !host && name != "wsl" {
            continue;
        }
        if std::iter::successors(snap.tree.parent(pid), |&p| snap.tree.parent(p)).take(8).any(|p| p == me) {
            continue;
        }
        let args = command_line(pid);
        // One just starting or exiting can't be read either, and says nothing about what it holds.
        if args.is_empty() && process_created_ms(pid).is_none_or(|at| now() * 1000.0 - (at as f64) < WSL_SETTLED_MS) {
            continue;
        }
        out.push(crate::wsl::Process { host, args });
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::ptr::null;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Instant;

    use kairos_core::event::Class;
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, TerminateProcess, CREATE_NEW_CONSOLE, PROCESS_INFORMATION, PROCESS_TERMINATE, STARTUPINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GetDesktopWindow, RegisterClassW, SetForegroundWindow,
        SetWindowLongW, WNDCLASSW, WS_CHILD, WS_EX_NOACTIVATE, WS_POPUP, WS_VISIBLE,
    };

    use super::*;

    fn classify(fg: &Foreground) -> Classified {
        super::classify(fg, &Exclusions::default())
    }

    const WAIT: Duration = Duration::from_secs(30);
    const RAISE_AFTER: Duration = Duration::from_secs(8);

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-win-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn same_dir(a: &Path, b: &Path) -> bool {
        matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
    }

    fn snapshot() -> Snapshot {
        let mut snap = Snapshot::default();
        snap.refresh();
        snap
    }

    #[test]
    fn focus_key_tracks_titles_when_they_matter() {
        let fg = |title: &str| Foreground { pid: 10, wclass: String::new(), title: title.into(), sessions: Vec::new(), window: 1 };
        let key = |exe: &str, title: &str| focus_key(1, &fg(title), exe);

        assert_ne!(key(&normalize("T3 Code (Beta).exe"), "T3 Code (Beta)"), key(&normalize("T3 Code (Beta).exe"), "kairos / Fix Windows"));
        assert_ne!(key(&normalize("T3 Code (Beta).exe"), "kairos / Thread A"), key(&normalize("T3 Code (Beta).exe"), "other / Thread B"));
        assert_ne!(key("code", "a.rs - one - Visual Studio Code"), key("code", "a.rs - two - Visual Studio Code"));
        assert_ne!(key("chrome", "Docs - Google Chrome"), key("chrome", "Claude - Google Chrome"));

        assert_eq!(key("windowsterminal", "PowerShell"), key("windowsterminal", "cargo build"));
        assert_ne!(key("windowsterminal", "PowerShell"), key("windowsterminal", "✳ Claude Code"));
        assert_ne!(key("windowsterminal", "ada@desk: ~/one"), key("windowsterminal", "ada@desk: ~/two"));

        let console = |title: &str| Foreground { pid: 10, wclass: CONSOLE_WINDOW.into(), title: title.into(), sessions: Vec::new(), window: 1 };
        assert_eq!(focus_key(1, &console("running"), "codex"), focus_key(1, &console("done"), "codex"));
        assert_ne!(focus_key(1, &console("Administrator: proj"), "wsl"), focus_key(1, &console("Administrator: ⠙ Fix | proj"), "wsl"));
        assert_ne!(focus_key(1, &console("Administrator: ada@desk: ~/one"), "wsl"), focus_key(1, &console("Administrator: ada@desk: ~/two"), "wsl"));
    }

    #[test]
    fn reads_own_and_child_processes() {
        let me = std::process::id();
        let snap = snapshot();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(snap.exe(me).unwrap().canonicalize().unwrap(), exe.canonicalize().unwrap());
        assert_eq!(snap.name(me), normalize(&exe.file_name().unwrap().to_string_lossy()));
        assert!(same_dir(&process_cwd(me).unwrap(), &std::env::current_dir().unwrap()));
        assert_eq!(snap.cmdline(me), std::env::args().collect::<Vec<_>>());
        assert!(process_created_ms(me).is_some_and(|ms| ms > 1_600_000_000_000));

        let dir = temp("child");
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "pause"])
            .current_dir(&dir)
            .env("KAIROS_TEST_ENV_VAR", "win-peb-ok")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let snap = snapshot();
        let parent = snap.tree().parent(pid);
        let under_me = snap.tree().descendants(me).iter().any(|&(c, _)| c == pid);
        let (name, exe) = (snap.name(pid), snap.exe(pid));
        let in_dir = snap.cwd(pid).is_some_and(|c| same_dir(&c, &dir));
        let args = snap.cmdline(pid);
        let env_val = snap.env_var(pid, "KAIROS_TEST_ENV_VAR");
        let created = snap.created_ms(pid);
        let held = console_clients(me);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(parent, Some(me));
        assert!(under_me);
        assert!(held.contains(&pid), "the child is not among the processes this one holds handles to: {held:?}");
        assert_eq!(name, "cmd");
        assert!(exe.unwrap().file_name().unwrap().eq_ignore_ascii_case("cmd.exe"));
        assert!(in_dir, "the child's working folder read from its PEB");
        assert_eq!(args[1..], ["/d", "/c", "pause"]);
        assert_eq!(env_val.as_deref(), Some("win-peb-ok"));
        assert!(created.is_some_and(|ms| ms > 1_600_000_000_000));
    }

    /// A shell in a console of its own, as a user starts one. `Command` would hand it this
    /// process's pipes, and cmd quits at the end of its input.
    struct Console {
        pid: u32,
        process: Handle,
    }

    impl Console {
        fn open(dir: &Path) -> Console {
            let mut line: Vec<u16> = "cmd.exe /d /k\0".encode_utf16().collect();
            let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
            let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
            let mut info = PROCESS_INFORMATION::default();
            let ok = unsafe {
                CreateProcessW(
                    null(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    CREATE_NEW_CONSOLE,
                    null(),
                    dir.as_ptr(),
                    &startup,
                    &mut info,
                )
            };
            assert!(ok != 0, "CreateProcessW: {}", std::io::Error::last_os_error());
            drop(Handle(info.hThread));
            Console { pid: info.dwProcessId, process: Handle(info.hProcess) }
        }
    }

    impl Drop for Console {
        fn drop(&mut self) {
            unsafe { TerminateProcess(self.process.0, 0) };
        }
    }

    struct App(Child);

    impl Drop for App {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn visible_windows() -> Vec<(HWND, u32)> {
        unsafe extern "system" fn add(hwnd: HWND, out: LPARAM) -> BOOL {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if IsWindowVisible(hwnd) != 0 {
                (*(out as *mut Vec<(HWND, u32)>)).push((hwnd, pid));
            }
            1
        }
        let mut out: Vec<(HWND, u32)> = Vec::new();
        unsafe { EnumWindows(Some(add), &mut out as *mut Vec<(HWND, u32)> as LPARAM) };
        out
    }

    fn window_of(is_target: impl Fn(u32) -> bool) -> Option<HWND> {
        visible_windows().into_iter().find(|&(_, pid)| is_target(pid)).map(|(hwnd, _)| hwnd)
    }

    /// A terminal can take the front before it shows the target's session, so each report is checked.
    fn front(
        rx: &Receiver<Option<Foreground>>,
        latest: &mut Option<Foreground>,
        what: &str,
        is_target: impl Fn(&Foreground) -> bool,
        window: impl Fn() -> Option<HWND>,
    ) -> Foreground {
        let start = Instant::now();
        let mut raised = false;
        let mut reports = Vec::new();
        while start.elapsed() < WAIT {
            if let Ok(report) = rx.recv_timeout(POLL) {
                reports.push(report.as_ref().map(|f| (f.pid, snapshot().name(f.pid), f.sessions.clone())));
                *latest = report;
            }
            if let Some(fg) = latest.as_ref().filter(|f| is_target(f)) {
                let (name, after) = (snapshot().name(fg.pid), start.elapsed().as_secs_f32());
                println!("front: {what} as pid {} ({name}), class {:?}, sessions {:?}, after {after:.1} s", fg.pid, fg.wclass, fg.sessions);
                return fg.clone();
            }
            if !raised && start.elapsed() >= RAISE_AFTER {
                raised = true;
                let ok = window().is_some_and(|hwnd| unsafe { SetForegroundWindow(hwnd) } != 0);
                println!("{what} is not in front after {RAISE_AFTER:?}, SetForegroundWindow: {ok}");
            }
        }
        panic!("{what} never came to the front, reports were {reports:?}, ConPTY sessions {:?}", sessions());
    }

    fn sessions() -> Vec<String> {
        let snap = snapshot();
        let named = |pid: u32| format!("{pid} {}", snap.name(pid));
        let session = |c: Pseudo| {
            let runs: Vec<_> = snap.session(c.root).into_iter().map(named).collect();
            let terminal = window_pid(c.window as HWND).map(named);
            let parent = snap.tree().parent(c.root).map(named);
            format!("{terminal:?} window {:#x} shows {} (child of {parent:?}, running {runs:?})", c.window, named(c.root))
        };
        pseudo_consoles().into_iter().map(session).collect()
    }

    fn runs(root: u32, pid: u32) -> bool {
        let snap = snapshot();
        snap.session(root).into_iter().any(|p| p == pid || snap.tree().descendants(p).iter().any(|&(c, _)| c == pid))
    }

    fn idle_backend_is_sane() {
        let ms = idle_ms().expect("GetLastInputInfo answers");
        let up = unsafe { GetTickCount64() };
        println!("idle: {:.1} s since the last input, up {:.0} s", f64::from(ms) / 1000.0, up as f64 / 1000.0);
        assert!(u64::from(ms) <= up, "idle for longer than the machine is up");
        let (tx, rx) = mpsc::channel();
        assert!(spawn_idle(tx));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Msg::PresenceReady)));
        if ms >= IDLE_MS {
            let next = std::iter::from_fn(|| rx.recv_timeout(POLL * 3).ok()).find(|m| !matches!(m, Msg::InputReady | Msg::Input(_)));
            assert!(matches!(next, Some(Msg::Idled)), "idle for {ms} ms but no Idled");
        }
    }

    // Needs an interactive desktop; .github/workflows/windows-check.yml runs it on a GitHub runner.
    #[test]
    #[ignore = "launches apps, needs an interactive Windows desktop"]
    fn windows_backends_on_real_apps() {
        idle_backend_is_sane();

        let tmp = temp("apps");
        let repo = tmp.join(format!("kairos-win-proj-{}", std::process::id()));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || focus(tx));
        let mut latest = None;

        let mut notepad = App(Command::new("notepad.exe").current_dir(&tmp).spawn().expect("notepad"));
        let is_notepad = |pid| snapshot().name(pid) == "notepad";
        let fg = front(&rx, &mut latest, "notepad", |f| is_notepad(f.pid), || window_of(is_notepad));
        let exe = Snapshot::default().exe(fg.pid).expect("notepad's exe");
        println!("notepad exe: {}", exe.display());
        assert!(exe.file_name().unwrap().eq_ignore_ascii_case("notepad.exe"));
        if notepad.0.try_wait().unwrap().is_none() {
            assert_eq!(fg.pid, notepad.0.id());
        }
        let c = classify(&fg);
        assert_eq!((c.class, c.app.as_str()), (Class::Other, "notepad"));

        // Which host draws it depends on the default terminal: a classic console window owned by
        // the shell (or its conhost), or a ConPTY terminal window that shows only the shell's session.
        let console = Console::open(&repo);
        let classic = |pid| pid == console.pid || snapshot().tree().parent(pid) == Some(console.pid);
        let conpty = |f: &Foreground| !f.sessions.is_empty() && f.sessions.iter().all(|&root| runs(root, console.pid));
        let window = || {
            window_of(classic)
                .or_else(|| pseudo_consoles().into_iter().find(|c| runs(c.root, console.pid)).map(|c| c.window as HWND))
        };
        let what = format!("the console (cmd {})", console.pid);
        let fg = front(&rx, &mut latest, &what, |f| classic(f.pid) || conpty(f), window);
        if fg.wclass == CONSOLE_WINDOW {
            assert!(classic(fg.pid));
            println!("console host: classic conhost");
        } else {
            assert!(conpty(&fg), "{:?} in front is neither a console window nor its terminal", fg.wclass);
            println!("console host: ConPTY in {}, sessions {:?}", snapshot().name(fg.pid), sessions());
        }
        let cwd = process_cwd(console.pid).expect("the console's working folder");
        assert!(same_dir(&cwd, &repo), "cwd {} is not {}", cwd.display(), repo.display());
        let c = classify(&fg);
        println!("classified the console: {c:?}");
        assert_eq!(c.class, Class::Terminal);
        let project = c.project.expect("terminal project");
        assert_eq!(project.id, repo.file_name().unwrap().to_string_lossy());
        assert!(same_dir(&project.root, &repo));

        drop((console, notepad));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn wt(args: &[&str]) -> bool {
        match Command::new("wt.exe").args(args).status() {
            Ok(status) => {
                assert!(status.success(), "wt {args:?}: {status}");
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => panic!("wt {args:?}: {e}"),
        }
    }

    fn sessions_in(dirs: &[PathBuf]) -> Vec<Pseudo> {
        let start = Instant::now();
        while start.elapsed() < WAIT {
            let open = pseudo_consoles();
            let found: Vec<Pseudo> = dirs
                .iter()
                .filter_map(|d| open.iter().copied().find(|c| process_cwd(c.root).is_some_and(|w| same_dir(&w, d))))
                .collect();
            if found.len() == dirs.len() {
                return found;
            }
            thread::sleep(POLL / 4);
        }
        panic!("no sessions in {dirs:?}, ConPTY sessions {:?}", sessions());
    }

    struct Shells(Vec<u32>);

    impl Drop for Shells {
        fn drop(&mut self) {
            for &pid in &self.0 {
                if let Some(h) = Handle::open(pid, PROCESS_TERMINATE) {
                    unsafe { TerminateProcess(h.0, 0) };
                }
            }
        }
    }

    #[test]
    fn conemu_shows_the_console_of_the_tab_on_screen() {
        let class: Vec<u16> = CONEMU_WINDOW.encode_utf16().chain([0]).collect();
        let wc = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), cbWndExtra: 4, lpszClassName: class.as_ptr(), ..Default::default() };
        assert_ne!(unsafe { RegisterClassW(&wc) }, 0);
        let open = |style, parent| {
            let h = unsafe { CreateWindowExW(WS_EX_NOACTIVATE, class.as_ptr(), null(), style, -500, -500, 50, 50, parent, null_mut(), null_mut(), null()) };
            assert!(!h.is_null());
            h
        };
        let window = open(WS_POPUP | WS_VISIBLE, null_mut());
        let (shown, hidden) = (open(WS_CHILD | WS_VISIBLE, window), open(WS_CHILD, window));
        // Windows of two processes stand in for the tabs' consoles.
        let desktop = unsafe { GetDesktopWindow() };
        let (me, other) = (std::process::id(), window_pid(desktop).unwrap());
        assert_ne!(me, other);
        assert_eq!(conemu_sessions(window), [0u32; 0], "no console yet");
        unsafe { SetWindowLongW(shown, 0, window as isize as i32) };
        unsafe { SetWindowLongW(hidden, 0, desktop as isize as i32) };
        assert_eq!(conemu_sessions(window), [me]);
        unsafe { DestroyWindow(window) };
    }

    // Needs an interactive desktop with Windows Terminal; .github/workflows/windows-check.yml runs it.
    #[test]
    #[ignore = "opens Windows Terminal, needs an interactive Windows desktop"]
    fn windows_terminal_follows_the_tab_in_use() {
        let tmp = temp("tabs");
        let repos: Vec<PathBuf> = ["a", "b", "c"]
            .iter()
            .map(|t| {
                let repo = tmp.join(format!("kairos-tab-{t}-{}", std::process::id()));
                std::fs::create_dir_all(repo.join(".git")).unwrap();
                repo
            })
            .collect();
        let dirs: Vec<String> = repos.iter().map(|r| r.to_string_lossy().into_owned()).collect();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || focus(tx));
        let mut latest = rx.recv_timeout(WAIT).expect("a first report");

        // Two tabs at once, as when Windows Terminal restores a session: either may be the one in use.
        let name = format!("kairos-tabs-{}", std::process::id());
        let cmd = ["cmd", "/d", "/k"];
        let mut args = vec!["-w", name.as_str(), "new-tab", "-d", dirs[0].as_str()];
        args.extend(cmd);
        args.extend([";", "new-tab", "-d", dirs[1].as_str()]);
        args.extend(cmd);
        if !wt(&args) {
            println!("no Windows Terminal here, skipped");
            return;
        }
        let mut tabs = sessions_in(&repos[..2]);
        let mut shells = Shells(tabs.iter().map(|t| t.root).collect());
        let window = tabs[0].window;
        assert_eq!(tabs[1].window, window, "both tabs in one window: {:?}", sessions());
        let raise = || Some(window as HWND);
        let mut both = vec![tabs[0].root, tabs[1].root];
        both.sort_unstable();
        let is_ours = |f: &Foreground| !f.sessions.is_empty() && f.sessions.iter().all(|r| both.contains(r));
        front(&rx, &mut latest, "the new window", is_ours, raise);

        let show = |latest: &mut Option<Foreground>, tabs: &[Pseudo], tab: usize, how: &str| {
            let fg = front(&rx, latest, &format!("tab {tab} after {how}"), |f| f.sessions == [tabs[tab].root], raise);
            let c = classify(&fg);
            println!("classified tab {tab}: {c:?}");
            assert_eq!(c.class, Class::Terminal);
            assert!(same_dir(&c.project.expect("a project").root, &repos[tab]));
        };
        let notepad = App(Command::new("notepad.exe").current_dir(&tmp).spawn().expect("notepad"));
        let is_notepad = |pid| snapshot().name(pid) == "notepad";
        let fg = front(&rx, &mut latest, "notepad", |f| is_notepad(f.pid), || window_of(is_notepad));
        assert!(fg.sessions.is_empty(), "notepad shows no terminal sessions: {:?}", fg.sessions);
        println!("back to the terminal: {}", unsafe { SetForegroundWindow(window as HWND) });
        show(&mut latest, &tabs, 1, "coming back, the tab that was in use");

        assert!(wt(&["-w", &name, "focus-tab", "-t", "0"]));
        show(&mut latest, &tabs, 0, "focus-tab 0");
        assert!(wt(&["-w", &name, "focus-tab", "-t", "1"]));
        show(&mut latest, &tabs, 1, "focus-tab 1");

        let mut args = vec!["-w", name.as_str(), "new-tab", "-d", dirs[2].as_str()];
        args.extend(cmd);
        assert!(wt(&args));
        tabs.push(sessions_in(&repos[2..])[0]);
        shells.0.push(tabs[2].root);
        show(&mut latest, &tabs, 2, "a new tab");
        assert!(wt(&["-w", &name, "focus-tab", "-t", "0"]));
        show(&mut latest, &tabs, 0, "focus-tab 0 again");

        drop((notepad, shells));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
