mod backend;
mod capture;
mod clients;
mod dbus;
mod dbus_idle;
#[cfg(test)]
mod desktop_tests;
mod gnome;
mod hyprland;
mod kwin;
mod niri;
mod owner;
mod presence;
mod procs;
#[cfg(test)]
#[path = "../../perf_polls.rs"]
mod perf_polls;
mod session;
mod supervisor;
mod sway;
mod toplevels;
mod wayland_idle;
mod x11;

use std::path::{Path, PathBuf};

use kairos_core::exclude::Exclusions;

use crate::classify::{classify_with, terminal_window, Classified};
use crate::platform::{ttys, Backends, Foreground, Sinks};

pub use capture::{capture, pointer, pointer_every};

pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

pub fn classify(fg: &Foreground, ex: &Exclusions) -> Classified {
    let mut snap = procs::ProcFs::scan();
    let terminal = terminal_window(&snap, fg.pid, &fg.wclass);
    if !fg.sessions.is_empty() {
        snap.show(fg.pid, &fg.sessions);
    }
    classify_with(&snap, fg.pid, &fg.wclass, &fg.title, terminal, ex)
}

pub fn display_env() -> std::collections::BTreeMap<&'static str, String> {
    session::discover().map(session::SessionEnv::into_vars).unwrap_or_default()
}

pub fn godot_holds(dir: &Path) -> bool {
    crate::classify::godot_holds(&procs::ProcFs::scan(), dir)
}

pub fn spawn(mut sinks: Sinks) -> Backends {
    let _ = kairos_core::gnome_extension::refresh_gnome_extension();
    // No backend tells keys from other input.
    let hooks = ttys::Hooks { scan: procs::ProcFs::scan, atime: procs::tty_atime, typed: |_| true };
    sinks.foreground = ttys::spawn(sinks.foreground, hooks);
    supervisor::spawn(sinks)
}
