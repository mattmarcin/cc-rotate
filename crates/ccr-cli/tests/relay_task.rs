//! `cc-rotate-relay`, what the local proxy's scheduled task runs on Windows, in a scratch data
//! folder: it runs `cc-rotate-ctl relay run` from its own folder, ends it when it ends itself, and
//! exits with its exit code. No request reaches Anthropic: none is sent.
#![cfg(windows)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use ccr_core::relay::RelayConfig;

/// Kills the program when the test ends, however it ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn relay_task(data: &Path) -> Running {
    Running(
        common::program(env!("CARGO_BIN_EXE_cc-rotate-relay"))
            .env("CC_ROTATE_DATA_DIR", data)
            .env("CC_ROTATE_PROFILE", data.join("no profile"))
            .env_remove("CC_ROTATE_RELAY_TEST_UPSTREAM")
            .spawn()
            .unwrap(),
    )
}

fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn data_folder(root: &Path) -> PathBuf {
    let data = root.join("data");
    drop(ccr_core::Store::open(&data.join("store.db")).unwrap());
    data
}

#[test]
fn the_relay_serves_and_ends_with_it() {
    let root = tempfile::tempdir().unwrap();
    let data = data_folder(root.path());
    let cfg = RelayConfig::create(&data.join("relay.json")).unwrap();
    let mut task = relay_task(&data);

    assert!(
        until(Duration::from_secs(20), || ccr_core::relay::answers(
            cfg.port
        )),
        "the relay never answered: {:?}",
        std::fs::read_to_string(data.join("logs/relay.log"))
    );
    assert!(task.0.try_wait().unwrap().is_none(), "it left the relay");

    // Ending it, as ending the task does, ends the relay.
    task.0.kill().unwrap();
    task.0.wait().unwrap();
    assert!(
        until(Duration::from_secs(10), || !ccr_core::relay::answers(
            cfg.port
        )),
        "the relay outlived it"
    );
}

#[test]
fn a_relay_that_cannot_start_fails_it_too() {
    let root = tempfile::tempdir().unwrap();
    // No `relay.json`: the relay says so in its log and exits with an error after a wait, and the
    // task, which restarts what fails, has to see that error.
    let data = data_folder(root.path());
    let mut task = relay_task(&data);

    let mut status = None;
    assert!(until(Duration::from_secs(30), || {
        status = task.0.try_wait().unwrap();
        status.is_some()
    }));
    assert_eq!(status.unwrap().code(), Some(1));
    let log = std::fs::read_to_string(data.join("logs/relay.log")).unwrap_or_default();
    assert!(log.contains("cannot start"), "{log}");
}
