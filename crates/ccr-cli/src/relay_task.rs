//! `cc-rotate-relay`: what the local proxy's Task Scheduler task runs on Windows (relay spec,
//! section 10).
//!
//! `cc-rotate-ctl` is a console program, so a task that starts it at logon opens a console window
//! for it, which stays open, empty, while the relay runs, and closing it ends the relay. This
//! program has no console (the Windows subsystem): it starts `cc-rotate-ctl relay run` from its
//! own folder with a console that has no window, waits for it, and exits with its exit code, so
//! the task sees the same result as when it ran the relay itself. The relay runs in a job that
//! ends it when this process ends, so ending the task ends the relay; what the relay starts
//! leaves the job, as it did before. The relay's console programs (`schtasks`, Claude Code for
//! renewals) share its windowless console, so none of them opens a window either.
//!
//! It marks the relay as the service's (`CC_ROTATE_RELAY_SERVICE`), which a task cannot do with an
//! environment variable of its own, so the relay waits for a relay a launcher started to end
//! instead of exiting at once, as it does under launchd and systemd.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use ccr_core::relay_service::{SERVICE_MARK_ENV, ctl_beside};

fn main() -> ExitCode {
    let ctl = match std::env::current_exe() {
        Ok(me) => ctl_beside(&me),
        Err(e) => return failed(&format!("cannot find its own program: {e}")),
    };
    let mut cmd = Command::new(&ctl);
    cmd.args(["relay", "run"])
        .env(SERVICE_MARK_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run(cmd, &ctl)
}

#[cfg(windows)]
fn run(mut cmd: Command, ctl: &std::path::Path) -> ExitCode {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut tree = match ccr_core::process::Tree::spawn_child_only(&mut cmd) {
        Ok(tree) => tree,
        Err(e) => return failed(&format!("cannot start {}: {e}", ctl.display())),
    };
    let code = match tree.child_mut().wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    };
    drop(tree);
    // Exit codes on Windows are 32-bit; `ExitCode` takes only a byte.
    std::process::exit(code);
}

/// Elsewhere the relay's service runs `cc-rotate-ctl relay run` itself; this only passes through.
#[cfg(not(windows))]
fn run(mut cmd: Command, ctl: &std::path::Path) -> ExitCode {
    match cmd.status() {
        Ok(status) => ExitCode::from(
            status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .unwrap_or(1),
        ),
        Err(e) => failed(&format!("cannot start {}: {e}", ctl.display())),
    }
}

/// One line in `relay.log`, where the relay says why it could not start, and an error exit.
fn failed(message: &str) -> ExitCode {
    if let Ok(dir) = ccr_core::Paths::default_data_dir() {
        let data = ccr_core::Paths::new(dir, PathBuf::new());
        ccr_relay::log_now(&data.relay_log(), &format!("cannot start: {message}"));
    }
    ExitCode::FAILURE
}
